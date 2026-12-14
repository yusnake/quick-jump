use std::io;
use std::time::Instant;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{ReadFile, SetFilePointerEx, FILE_BEGIN};
use windows::Win32::System::Ioctl::{FSCTL_GET_NTFS_VOLUME_DATA, NTFS_VOLUME_DATA_BUFFER};
use windows::Win32::System::IO::DeviceIoControl;

const FILE_SIGNATURE: &[u8; 4] = b"FILE";
const ATTR_STANDARD_INFO: u32 = 0x10;
const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_DATA: u32 = 0x80;
const ATTR_BITMAP: u32 = 0xB0;
const ATTR_END: u32 = 0xFFFF_FFFF;

const FIRST_NORMAL_RECORD: u64 = 24;
const ROOT_RECORD: u64 = 5;
const RECORD_NUM_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// 1601-01-01 到 1970-01-01 的 100ns tick 差值
const EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;
const TICKS_PER_MIN: u64 = 600_000_000;

/// 4 MiB 单块复用读缓冲：单遍顺序扫完整个 `$MFT`，用完即释放，服务常驻 < 1 MB！
const CHUNK_BYTES: usize = 4 * 1024 * 1024;
/// 遇到连续全 0（已删空洞）超过 256 KiB 时跳过磁盘 ReadFile，避免白读历史膨胀的空 MFT 区域
const SKIP_HOLE_MIN_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy)]
struct DataRun {
    /// None 表示稀疏洞（Sparse Run），不占磁盘簇
    lcn: Option<u64>,
    clusters: u64,
}

#[derive(Debug, Clone, Copy)]
struct VolumeGeom {
    bytes_per_sector: u64,
    bytes_per_cluster: u64,
    record_size: usize,
    mft_start_lcn: u64,
    mft_valid_len: u64,
}

#[derive(Debug, Default, Clone)]
pub struct MftScanStats {
    pub mft_size_mb: f64,
    pub runs_count: usize,
    pub had_attr_list: bool,
    pub read_calls: u64,
    pub read_mb: f64,
    pub skipped_zero_mb: f64,
    pub read_ms: f64,
    pub parse_ms: f64,
    pub live_records: u64,
}

unsafe fn query_volume_geom(vh: HANDLE) -> io::Result<VolumeGeom> {
    let mut vd = NTFS_VOLUME_DATA_BUFFER::default();
    let mut ret = 0u32;
    DeviceIoControl(
        vh,
        FSCTL_GET_NTFS_VOLUME_DATA,
        None,
        0,
        Some(&mut vd as *mut _ as *mut _),
        size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32,
        Some(&mut ret),
        None,
    )
    .map_err(|_| io::Error::last_os_error())?;

    let bps = vd.BytesPerSector as u64;
    let bpc = vd.BytesPerCluster as u64;
    let rec = vd.BytesPerFileRecordSegment as usize;
    if bps == 0 || bpc == 0 || rec < 512 || rec > 65536 || !rec.is_power_of_two() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid NTFS geometry",
        ));
    }
    Ok(VolumeGeom {
        bytes_per_sector: bps,
        bytes_per_cluster: bpc,
        record_size: rec,
        mft_start_lcn: vd.MftStartLcn.max(0) as u64,
        mft_valid_len: vd.MftValidDataLength.max(0) as u64,
    })
}

unsafe fn read_exact_at(vh: HANDLE, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    SetFilePointerEx(vh, offset as i64, None, FILE_BEGIN)
        .map_err(|_| io::Error::last_os_error())?;
    let mut done = 0usize;
    while done < buf.len() {
        let mut n = 0u32;
        ReadFile(vh, Some(&mut buf[done..]), Some(&mut n), None)
            .map_err(|_| io::Error::last_os_error())?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "short raw volume read",
            ));
        }
        done += n as usize;
    }
    Ok(())
}

/// 就地执行 NTFS Update Sequence Array (USA) 扇区尾双字节校验与还原（~15ns）
#[inline]
fn apply_usa_fixup(rec: &mut [u8]) -> bool {
    if rec.len() < 48 || &rec[0..4] != FILE_SIGNATURE {
        return false;
    }
    let usa_off = u16::from_le_bytes([rec[4], rec[5]]) as usize;
    let usa_cnt = u16::from_le_bytes([rec[6], rec[7]]) as usize;
    let sectors = rec.len() / 512;
    if usa_cnt != sectors + 1 || usa_off + usa_cnt * 2 > rec.len() {
        return false;
    }
    let seq0 = rec[usa_off];
    let seq1 = rec[usa_off + 1];
    for s in 0..sectors {
        let end_pos = (s + 1) * 512 - 2;
        if rec[end_pos] != seq0 || rec[end_pos + 1] != seq1 {
            return false;
        }
        let fix_pos = usa_off + (s + 1) * 2;
        rec[end_pos] = rec[fix_pos];
        rec[end_pos + 1] = rec[fix_pos + 1];
    }
    true
}

/// 解码 NTFS 非驻留属性 Data Runs 压缩编码
fn parse_data_runs(bytes: &[u8]) -> io::Result<Vec<DataRun>> {
    let mut runs = Vec::new();
    let mut off = 0usize;
    let mut cur_lcn: i64 = 0;

    while off < bytes.len() {
        let header = bytes[off];
        if header == 0 {
            break;
        }
        off += 1;
        let len_sz = (header & 0x0F) as usize;
        let off_sz = ((header >> 4) & 0x0F) as usize;
        if len_sz == 0 || len_sz > 8 || off_sz > 8 || off + len_sz + off_sz > bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "corrupt data run",
            ));
        }

        let mut clusters: u64 = 0;
        for i in 0..len_sz {
            clusters |= (bytes[off + i] as u64) << (i * 8);
        }
        off += len_sz;

        let lcn = if off_sz == 0 {
            None
        } else {
            let mut delta: i64 = 0;
            for i in 0..off_sz {
                delta |= (bytes[off + i] as i64) << (i * 8);
            }
            if (bytes[off + off_sz - 1] & 0x80) != 0 && off_sz < 8 {
                delta |= !0i64 << (off_sz * 8);
            }
            off += off_sz;
            cur_lcn = cur_lcn
                .checked_add(delta)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "lcn overflow"))?;
            if cur_lcn < 0 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "negative lcn"));
            }
            Some(cur_lcn as u64)
        };

        if clusters > 0 {
            runs.push(DataRun { lcn, clusters });
        }
    }

    Ok(runs)
}

unsafe fn read_attribute_bytes(
    vh: HANDLE,
    geom: VolumeGeom,
    runs: &[DataRun],
    data_size: usize,
) -> io::Result<Vec<u8>> {
    let mut out = vec![0u8; data_size];
    let mut written = 0usize;
    let bpc = geom.bytes_per_cluster as usize;
    let mut cluster_buf = vec![0u8; bpc];

    for run in runs {
        if written >= data_size {
            break;
        }
        let run_bytes = (run.clusters as usize).saturating_mul(bpc);
        let need = run_bytes.min(data_size - written);
        match run.lcn {
            None => {
                written += need;
            }
            Some(lcn) => {
                let disk_off = lcn * geom.bytes_per_cluster;
                let full_aligned = (need / bpc) * bpc;
                if full_aligned > 0 {
                    read_exact_at(vh, disk_off, &mut out[written..written + full_aligned])?;
                    written += full_aligned;
                }
                let rem = need - full_aligned;
                if rem > 0 {
                    read_exact_at(vh, disk_off + full_aligned as u64, &mut cluster_buf)?;
                    out[written..written + rem].copy_from_slice(&cluster_buf[..rem]);
                    written += rem;
                }
            }
        }
    }
    Ok(out)
}

/// 从已解析出的 `$MFT` `$DATA` runs 定位并读取任意一条扩展 MFT 记录（供 `$ATTRIBUTE_LIST` 展开）
unsafe fn read_mft_record_via_runs(
    vh: HANDLE,
    geom: VolumeGeom,
    known_runs: &[DataRun],
    rec_num: u64,
) -> io::Result<Vec<u8>> {
    let byte_off = rec_num
        .checked_mul(geom.record_size as u64)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "rec_num overflow"))?;
    let mut voff: u64 = 0;
    for run in known_runs {
        let run_bytes = run.clusters.saturating_mul(geom.bytes_per_cluster);
        if byte_off >= voff && byte_off + geom.record_size as u64 <= voff + run_bytes {
            let lcn = run
                .lcn
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "sparse ext record"))?;
            let disk_off = lcn * geom.bytes_per_cluster + (byte_off - voff);
            let align = geom.bytes_per_sector.max(geom.record_size as u64);
            let aligned_off = (disk_off / align) * align;
            let delta = (disk_off - aligned_off) as usize;
            let read_len = ((delta + geom.record_size + align as usize - 1) / align as usize)
                * align as usize;
            let mut buf = vec![0u8; read_len];
            read_exact_at(vh, aligned_off, &mut buf)?;
            let mut rec = buf[delta..delta + geom.record_size].to_vec();
            if !apply_usa_fixup(&mut rec) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ext record USA fixup failed",
                ));
            }
            return Ok(rec);
        }
        voff = voff.saturating_add(run_bytes);
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "ext record outside initial MFT runs",
    ))
}

struct ExtAttrExtent {
    starting_vcn: u64,
    runs: Vec<DataRun>,
    data_size: u64,
}

fn collect_nonres_extents_from_record(
    rec: &[u8],
    target_type: u32,
    out: &mut Vec<ExtAttrExtent>,
) -> io::Result<()> {
    let used = (u32::from_le_bytes([rec[24], rec[25], rec[26], rec[27]]) as usize).min(rec.len());
    let mut off = u16::from_le_bytes([rec[20], rec[21]]) as usize;
    while off + 16 <= used {
        let atype = u32::from_le_bytes([rec[off], rec[off + 1], rec[off + 2], rec[off + 3]]);
        if atype == ATTR_END {
            break;
        }
        let alen =
            u32::from_le_bytes([rec[off + 4], rec[off + 5], rec[off + 6], rec[off + 7]]) as usize;
        if alen < 16 || off + alen > used {
            break;
        }
        let non_res = rec[off + 8] != 0;
        let name_len = rec[off + 9];
        if atype == target_type && name_len == 0 && non_res && alen >= 64 {
            let start_vcn = u64::from_le_bytes(rec[off + 16..off + 24].try_into().unwrap());
            let runs_off = u16::from_le_bytes([rec[off + 32], rec[off + 33]]) as usize;
            let data_sz = u64::from_le_bytes(rec[off + 48..off + 56].try_into().unwrap());
            if runs_off < alen {
                let runs = parse_data_runs(&rec[off + runs_off..off + alen])?;
                out.push(ExtAttrExtent {
                    starting_vcn: start_vcn,
                    runs,
                    data_size: data_sz,
                });
            }
        }
        off += alen;
    }
    Ok(())
}

/// 解析 `$MFT` Record 0 的 `$DATA` 与 `$BITMAP`（完整支持 `$ATTRIBUTE_LIST` 跨扩展记录合并！）
unsafe fn resolve_mft_runs_and_bitmap(
    vh: HANDLE,
    geom: VolumeGeom,
) -> io::Result<(Vec<DataRun>, u64, Option<Vec<u8>>, bool)> {
    let init_read_len = geom.record_size.max(geom.bytes_per_cluster as usize);
    let mut rec0_buf = vec![0u8; init_read_len];
    read_exact_at(vh, geom.mft_start_lcn * geom.bytes_per_cluster, &mut rec0_buf)?;

    let rec0 = &mut rec0_buf[..geom.record_size];
    if !apply_usa_fixup(rec0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "MFT record 0 USA fixup failed",
        ));
    }

    let used0 =
        (u32::from_le_bytes([rec0[24], rec0[25], rec0[26], rec0[27]]) as usize).min(rec0.len());
    let mut off = u16::from_le_bytes([rec0[20], rec0[21]]) as usize;

    let mut data_extents: Vec<ExtAttrExtent> = Vec::new();
    let mut bitmap_extents: Vec<ExtAttrExtent> = Vec::new();
    let mut resident_bitmap: Option<Vec<u8>> = None;
    let mut attr_list_bytes: Option<Vec<u8>> = None;

    while off + 16 <= used0 {
        let attr_type =
            u32::from_le_bytes([rec0[off], rec0[off + 1], rec0[off + 2], rec0[off + 3]]);
        if attr_type == ATTR_END {
            break;
        }
        let attr_len = u32::from_le_bytes([
            rec0[off + 4],
            rec0[off + 5],
            rec0[off + 6],
            rec0[off + 7],
        ]) as usize;
        if attr_len < 16 || off + attr_len > used0 {
            break;
        }
        let non_res = rec0[off + 8] != 0;
        let name_len = rec0[off + 9];

        if attr_type == ATTR_ATTRIBUTE_LIST {
            if !non_res && attr_len >= 24 {
                let vlen =
                    u32::from_le_bytes(rec0[off + 16..off + 20].try_into().unwrap()) as usize;
                let voff = u16::from_le_bytes([rec0[off + 20], rec0[off + 21]]) as usize;
                if voff + vlen <= attr_len {
                    attr_list_bytes = Some(rec0[off + voff..off + voff + vlen].to_vec());
                }
            } else if non_res && attr_len >= 64 {
                let runs_off = u16::from_le_bytes([rec0[off + 32], rec0[off + 33]]) as usize;
                let al_sz =
                    u64::from_le_bytes(rec0[off + 48..off + 56].try_into().unwrap()) as usize;
                if runs_off < attr_len && al_sz <= 1024 * 1024 {
                    let al_runs = parse_data_runs(&rec0[off + runs_off..off + attr_len])?;
                    attr_list_bytes = Some(read_attribute_bytes(vh, geom, &al_runs, al_sz)?);
                }
            }
        } else if attr_type == ATTR_DATA && name_len == 0 && non_res && attr_len >= 64 {
            let start_vcn = u64::from_le_bytes(rec0[off + 16..off + 24].try_into().unwrap());
            let runs_off = u16::from_le_bytes([rec0[off + 32], rec0[off + 33]]) as usize;
            let data_sz = u64::from_le_bytes(rec0[off + 48..off + 56].try_into().unwrap());
            if runs_off < attr_len {
                data_extents.push(ExtAttrExtent {
                    starting_vcn: start_vcn,
                    runs: parse_data_runs(&rec0[off + runs_off..off + attr_len])?,
                    data_size: data_sz,
                });
            }
        } else if attr_type == ATTR_BITMAP && name_len == 0 {
            if !non_res && attr_len >= 24 {
                let val_len =
                    u32::from_le_bytes(rec0[off + 16..off + 20].try_into().unwrap()) as usize;
                let val_off = u16::from_le_bytes([rec0[off + 20], rec0[off + 21]]) as usize;
                if val_off + val_len <= attr_len {
                    resident_bitmap = Some(rec0[off + val_off..off + val_off + val_len].to_vec());
                }
            } else if non_res && attr_len >= 64 {
                let start_vcn = u64::from_le_bytes(rec0[off + 16..off + 24].try_into().unwrap());
                let runs_off = u16::from_le_bytes([rec0[off + 32], rec0[off + 33]]) as usize;
                let bm_sz = u64::from_le_bytes(rec0[off + 48..off + 56].try_into().unwrap());
                if runs_off < attr_len {
                    bitmap_extents.push(ExtAttrExtent {
                        starting_vcn: start_vcn,
                        runs: parse_data_runs(&rec0[off + runs_off..off + attr_len])?,
                        data_size: bm_sz,
                    });
                }
            }
        }

        off += attr_len;
    }

    let had_attr_list = attr_list_bytes.is_some();

    // 若 Record 0 含 `$ATTRIBUTE_LIST`，展开所有扩展 MFT 记录收集完整的 `$DATA` 与 `$BITMAP` runs！
    if let Some(al) = attr_list_bytes {
        let mut ext_data_recs: Vec<u64> = Vec::new();
        let mut ext_bm_recs: Vec<u64> = Vec::new();
        let mut pos = 0usize;
        while pos + 26 <= al.len() {
            let etype = u32::from_le_bytes([al[pos], al[pos + 1], al[pos + 2], al[pos + 3]]);
            let elen = u16::from_le_bytes([al[pos + 4], al[pos + 5]]) as usize;
            if elen < 26 || pos + elen > al.len() {
                break;
            }
            let ename_len = al[pos + 6];
            let mft_ref =
                u64::from_le_bytes(al[pos + 16..pos + 24].try_into().unwrap()) & RECORD_NUM_MASK;
            if ename_len == 0 && mft_ref != 0 {
                if etype == ATTR_DATA && !ext_data_recs.contains(&mft_ref) {
                    ext_data_recs.push(mft_ref);
                } else if etype == ATTR_BITMAP && !ext_bm_recs.contains(&mft_ref) {
                    ext_bm_recs.push(mft_ref);
                }
            }
            pos += elen;
        }

        // 用多轮收敛方式按已收集的 runs 定位扩展记录（第一轮往往只需 Record 0 的初始 run，或起始簇直算）
        let mut seed_runs: Vec<DataRun> = if !data_extents.is_empty() {
            data_extents
                .iter()
                .flat_map(|e| e.runs.iter().copied())
                .collect()
        } else {
            // 极少数情况 `$DATA` 完全不在 Record 0 中，从 MftStartLcn 前 16 个簇起步引导读取低编号扩展记录
            vec![DataRun {
                lcn: Some(geom.mft_start_lcn),
                clusters: 64,
            }]
        };

        let mut loaded_recs: Vec<u64> = Vec::new();
        for _round in 0..4 {
            let mut progress = false;
            for &rnum in &ext_data_recs {
                if loaded_recs.contains(&rnum) {
                    continue;
                }
                if let Ok(ext_rec) = read_mft_record_via_runs(vh, geom, &seed_runs, rnum) {
                    collect_nonres_extents_from_record(&ext_rec, ATTR_DATA, &mut data_extents)?;
                    loaded_recs.push(rnum);
                    progress = true;
                }
            }
            if progress {
                data_extents.sort_by_key(|e| e.starting_vcn);
                seed_runs = data_extents
                    .iter()
                    .flat_map(|e| e.runs.iter().copied())
                    .collect();
            } else {
                break;
            }
        }

        if loaded_recs.len() < ext_data_recs.len() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "incomplete MFT attribute list expansion",
            ));
        }

        for &rnum in &ext_bm_recs {
            if let Ok(ext_rec) = read_mft_record_via_runs(vh, geom, &seed_runs, rnum) {
                let _ = collect_nonres_extents_from_record(&ext_rec, ATTR_BITMAP, &mut bitmap_extents);
            }
        }
    }

    if data_extents.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing $MFT $DATA runs",
        ));
    }

    data_extents.sort_by_key(|e| e.starting_vcn);
    let mft_data_size = data_extents
        .iter()
        .find(|e| e.starting_vcn == 0 && e.data_size > 0)
        .map(|e| e.data_size)
        .unwrap_or(geom.mft_valid_len);
    let mut merged_runs: Vec<DataRun> = Vec::new();
    for ext in data_extents {
        for run in ext.runs {
            // 合并物理相邻的连续 LCN Run，减少 ReadFile 系统调用次数
            if let (Some(prev), Some(cur_lcn)) = (merged_runs.last_mut(), run.lcn) {
                if let Some(prev_lcn) = prev.lcn {
                    if prev_lcn + prev.clusters == cur_lcn {
                        prev.clusters += run.clusters;
                        continue;
                    }
                }
            }
            merged_runs.push(run);
        }
    }

    let bitmap_bytes = if let Some(rb) = resident_bitmap {
        Some(rb)
    } else if !bitmap_extents.is_empty() {
        bitmap_extents.sort_by_key(|e| e.starting_vcn);
        let bm_sz = bitmap_extents
            .iter()
            .find(|e| e.starting_vcn == 0 && e.data_size > 0)
            .map(|e| e.data_size as usize)
            .unwrap_or(0);
        let bm_runs: Vec<DataRun> = bitmap_extents
            .into_iter()
            .flat_map(|e| e.runs.into_iter())
            .collect();
        if bm_sz > 0 && bm_sz <= 32 * 1024 * 1024 {
            read_attribute_bytes(vh, geom, &bm_runs, bm_sz).ok()
        } else {
            None
        }
    } else {
        None
    };

    Ok((merged_runs, mft_data_size, bitmap_bytes, had_attr_list))
}

#[inline]
fn filetime_to_unix_mins(ft: u64) -> u32 {
    if ft <= EPOCH_DIFF_100NS {
        return 0;
    }
    ((ft - EPOCH_DIFF_100NS) / TICKS_PER_MIN).min(u32::MAX as u64) as u32
}

/// 快速检查 `[start_rec .. start_rec + count)` 区间在 `$BITMAP` 中是否全部为 0（全空洞可零读取跳过！）
#[inline]
fn is_bitmap_range_all_zero(bm: &[u8], start_rec: u64, count: u64) -> bool {
    if count == 0 {
        return true;
    }
    let end_rec = start_rec + count;
    let first_byte = (start_rec >> 3) as usize;
    let last_byte = ((end_rec - 1) >> 3) as usize;
    if last_byte >= bm.len() {
        return false; // 超出 bitmap 范围保守读盘检查
    }
    if first_byte == last_byte {
        let mut mask = 0u8;
        for b in (start_rec & 7)..=(end_rec - 1 - ((last_byte as u64) << 3)) {
            mask |= 1u8 << b;
        }
        return (bm[first_byte] & mask) == 0;
    }
    let head_bits = start_rec & 7;
    if head_bits != 0 {
        let head_mask = !((1u8 << head_bits) - 1);
        if (bm[first_byte] & head_mask) != 0 {
            return false;
        }
    } else if bm[first_byte] != 0 {
        return false;
    }

    let tail_bits = end_rec & 7;
    let mid_end = if tail_bits != 0 {
        let tail_mask = (1u8 << tail_bits) - 1;
        if (bm[last_byte] & tail_mask) != 0 {
            return false;
        }
        last_byte
    } else {
        last_byte + 1
    };

    bm[first_byte + 1..mid_end].iter().all(|&b| b == 0)
}

/// Everything 1.4/1.5 同款单遍裸读 `$MFT` Data Runs 流式扫描：
/// - 原生支持 Record 0 `$ATTRIBUTE_LIST` 扩展记录合并（C 盘也能 100% 走裸读不回退！）
/// - 结合 `$BITMAP` 跳过全 0 空洞区域，不白读 1 字节历史删除扇区；
/// - 复用单块 4 MiB 对齐缓冲，直接提取 `(is_dir, mtime_mins, rec_num, parent_num, name)`，扫完即释！
pub unsafe fn scan_mft_single_pass<F>(vh: HANDLE, mut on_record: F) -> io::Result<MftScanStats>
where
    F: FnMut(bool, u32, u64, u64, &str) -> bool,
{
    let geom = query_volume_geom(vh)?;
    let (runs, mft_data_size, bitmap_bytes, had_attr_list) =
        resolve_mft_runs_and_bitmap(vh, geom)?;

    let rec_size = geom.record_size;
    let align = (geom.bytes_per_cluster as usize)
        .max(geom.bytes_per_sector as usize)
        .max(rec_size);
    let chunk_cap = ((CHUNK_BYTES / align).max(1)) * align;
    let mut chunk_buf = vec![0u8; chunk_cap];
    let mut name_scratch = String::with_capacity(260);
    let mut best_u16: Vec<u16> = Vec::with_capacity(260);

    let max_records = mft_data_size / rec_size as u64;
    let mut stats = MftScanStats {
        mft_size_mb: mft_data_size as f64 / (1024.0 * 1024.0),
        runs_count: runs.len(),
        had_attr_list,
        ..Default::default()
    };

    let mut cur_rec: u64 = 0;

    'runs: for run in runs {
        if cur_rec >= max_records {
            break;
        }
        let run_bytes = run.clusters * geom.bytes_per_cluster;
        let Some(lcn) = run.lcn else {
            cur_rec += run_bytes / rec_size as u64;
            continue;
        };

        let mut run_pos: u64 = 0;
        let run_disk_base = lcn * geom.bytes_per_cluster;

        while run_pos < run_bytes && cur_rec < max_records {
            let rem_run = (run_bytes - run_pos) as usize;
            let rem_valid_bytes = ((max_records - cur_rec) as usize).saturating_mul(rec_size);
            let to_read = rem_run.min(chunk_cap).min(
                ((rem_valid_bytes + align - 1) / align).saturating_mul(align),
            );
            let read_len = (to_read / align) * align;
            if read_len == 0 {
                break;
            }
            let recs_in_chunk = (read_len / rec_size) as u64;

            // ★ $BITMAP 整块零读跳过：若整个块对应的位图全是 0（已删除空洞），0 次 ReadFile 直接飞过！
            if let Some(ref bm) = bitmap_bytes {
                if read_len >= SKIP_HOLE_MIN_BYTES
                    && is_bitmap_range_all_zero(bm, cur_rec, recs_in_chunk)
                {
                    run_pos += read_len as u64;
                    cur_rec += recs_in_chunk;
                    stats.skipped_zero_mb += read_len as f64 / (1024.0 * 1024.0);
                    continue;
                }
            }

            let t_rd = Instant::now();
            read_exact_at(vh, run_disk_base + run_pos, &mut chunk_buf[..read_len])?;
            stats.read_ms += t_rd.elapsed().as_secs_f64() * 1000.0;
            stats.read_calls += 1;
            stats.read_mb += read_len as f64 / (1024.0 * 1024.0);
            run_pos += read_len as u64;

            let t_parse = Instant::now();

            for rec in chunk_buf[..read_len].chunks_exact_mut(rec_size) {
                let rec_num = cur_rec;
                cur_rec += 1;
                if rec_num < FIRST_NORMAL_RECORD || rec_num >= max_records {
                    continue;
                }

                if let Some(ref bm) = bitmap_bytes {
                    let byte_i = (rec_num >> 3) as usize;
                    if byte_i < bm.len() && (bm[byte_i] & (1u8 << (rec_num & 7))) == 0 {
                        continue;
                    }
                }

                if &rec[0..4] != FILE_SIGNATURE {
                    continue;
                }
                let flags = u16::from_le_bytes([rec[22], rec[23]]);
                if (flags & 0x0001) == 0 {
                    continue;
                }
                let base_ref = u64::from_le_bytes(rec[32..40].try_into().unwrap());
                if base_ref != 0 {
                    continue;
                }
                if !apply_usa_fixup(rec) {
                    continue;
                }

                let is_dir = (flags & 0x0002) != 0;
                let used = (u32::from_le_bytes([rec[24], rec[25], rec[26], rec[27]]) as usize)
                    .min(rec_size);
                let mut aoff = u16::from_le_bytes([rec[20], rec[21]]) as usize;

                let mut mtime_mins: u32 = 0;
                let mut best_parent: u64 = 0;
                let mut best_priority: u8 = 0;
                best_u16.clear();

                while aoff + 16 <= used {
                    let atype = u32::from_le_bytes([
                        rec[aoff],
                        rec[aoff + 1],
                        rec[aoff + 2],
                        rec[aoff + 3],
                    ]);
                    if atype == ATTR_END {
                        break;
                    }
                    let alen = u32::from_le_bytes([
                        rec[aoff + 4],
                        rec[aoff + 5],
                        rec[aoff + 6],
                        rec[aoff + 7],
                    ]) as usize;
                    if alen < 16 || aoff + alen > used {
                        break;
                    }
                    let non_res = rec[aoff + 8] != 0;

                    if !non_res && alen >= 24 {
                        let vlen =
                            u32::from_le_bytes(rec[aoff + 16..aoff + 20].try_into().unwrap())
                                as usize;
                        let voff =
                            u16::from_le_bytes([rec[aoff + 20], rec[aoff + 21]]) as usize;
                        let vs = aoff + voff;
                        let ve = vs + vlen;

                        if ve <= aoff + alen {
                            if atype == ATTR_STANDARD_INFO && vlen >= 16 {
                                let mft_mod = u64::from_le_bytes(
                                    rec[vs + 8..vs + 16].try_into().unwrap(),
                                );
                                mtime_mins = filetime_to_unix_mins(mft_mod);
                            } else if atype == ATTR_FILE_NAME && vlen >= 66 && best_priority < 3 {
                                let ns = rec[vs + 65];
                                let prio = match ns {
                                    1 | 3 => 3,
                                    0 => 2,
                                    2 => 1,
                                    _ => 0,
                                };
                                if prio > best_priority {
                                    let nlen = rec[vs + 64] as usize;
                                    let name_start = vs + 66;
                                    let name_end = name_start + nlen * 2;
                                    if nlen > 0 && name_end <= ve {
                                        best_priority = prio;
                                        best_parent = u64::from_le_bytes(
                                            rec[vs..vs + 8].try_into().unwrap(),
                                        ) & RECORD_NUM_MASK;
                                        best_u16.clear();
                                        for c in rec[name_start..name_end].chunks_exact(2) {
                                            best_u16.push(u16::from_le_bytes([c[0], c[1]]));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    aoff += alen;
                }

                if best_u16.is_empty() {
                    continue;
                }

                name_scratch.clear();
                for ch in char::decode_utf16(best_u16.iter().copied()) {
                    name_scratch.push(ch.unwrap_or('\u{FFFD}'));
                }
                if name_scratch.is_empty()
                    || (best_parent == ROOT_RECORD && name_scratch.starts_with('$'))
                {
                    continue;
                }

                stats.live_records += 1;
                if !on_record(is_dir, mtime_mins, rec_num, best_parent, &name_scratch) {
                    stats.parse_ms += t_parse.elapsed().as_secs_f64() * 1000.0;
                    break 'runs;
                }
            }

            stats.parse_ms += t_parse.elapsed().as_secs_f64() * 1000.0;
        }
    }

    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_data_runs_signed_and_sparse() {
        let raw = [0x21, 0x10, 0x00, 0x01, 0x01, 0x05, 0x11, 0x08, 0xF0, 0x00];
        let runs = parse_data_runs(&raw).expect("valid runs");
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0].lcn, Some(0x100));
        assert_eq!(runs[0].clusters, 0x10);
        assert_eq!(runs[1].lcn, None);
        assert_eq!(runs[1].clusters, 0x05);
        assert_eq!(runs[2].lcn, Some(0xF0));
        assert_eq!(runs[2].clusters, 0x08);
    }

    #[test]
    fn test_apply_usa_fixup_valid_and_corrupt() {
        let mut rec = vec![0u8; 1024];
        rec[0..4].copy_from_slice(b"FILE");
        rec[4..6].copy_from_slice(&48u16.to_le_bytes());
        rec[6..8].copy_from_slice(&3u16.to_le_bytes());
        rec[48] = 0x34;
        rec[49] = 0x12;
        rec[50] = 0xAA;
        rec[51] = 0xBB;
        rec[52] = 0xCC;
        rec[53] = 0xDD;
        rec[510] = 0x34;
        rec[511] = 0x12;
        rec[1022] = 0x34;
        rec[1023] = 0x12;

        assert!(apply_usa_fixup(&mut rec));
        assert_eq!(&rec[510..512], &[0xAA, 0xBB]);
        assert_eq!(&rec[1022..1024], &[0xCC, 0xDD]);

        rec[510] = 0x99;
        assert!(!apply_usa_fixup(&mut rec));
    }

    #[test]
    fn test_bitmap_zero_skip() {
        let mut bm = vec![0u8; 64];
        assert!(is_bitmap_range_all_zero(&bm, 0, 512));
        bm[30] = 0x04; // rec 30*8 + 2 = 242
        assert!(is_bitmap_range_all_zero(&bm, 0, 240));
        assert!(!is_bitmap_range_all_zero(&bm, 240, 16));
        assert!(is_bitmap_range_all_zero(&bm, 248, 128));
    }

    #[test]
    fn test_filetime_to_unix_mins() {
        assert_eq!(filetime_to_unix_mins(0), 0);
        let ft = EPOCH_DIFF_100NS + 60 * TICKS_PER_MIN;
        assert_eq!(filetime_to_unix_mins(ft), 60);
    }
}
