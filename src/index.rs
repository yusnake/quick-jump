use crate::config::{AppConfig, RecentStore, ShortcutKind};
use crate::win32_bridge::to_wide;
use memchr::memmem;
use pinyin::ToPinyinMulti;
use rayon::prelude::*;
use smallvec::SmallVec;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use walkdir::WalkDir;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_PIPE_BUSY, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, MoveFileExW, ReadFile, WriteFile, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    FILE_SHARE_NONE, MOVEFILE_REPLACE_EXISTING, OPEN_EXISTING,
};
use windows::Win32::System::IO::CancelIoEx;
use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};

const MFT_PIPE_NAME: &str = r"\\.\pipe\QuickJump_Mft_v1";

// 客户端 -> 服务端命令码
const CMD_FULL_SNAPSHOT: u8 = 0x01;
const CMD_RESUME_USN: u8 = 0x02;
const CMD_SCAN_VOLUMES: u8 = 0x03;

// 服务端 -> 客户端消息帧类型
const MSG_SNAPSHOT_BATCH: u8 = 0x01;
const MSG_SNAPSHOT_END: u8 = 0x02;
const MSG_USN_UPSERT: u8 = 0x03;
const MSG_USN_DELETE: u8 = 0x04;
const MSG_HEARTBEAT: u8 = 0x05;
const MSG_VOL_CURSORS: u8 = 0x06;
const MSG_RESUME_OK: u8 = 0x07;
const MSG_RESUME_NEED_FULL: u8 = 0x08;

// index.qjc 二进制快照文件魔数与版本（v3 新增按卷作用域哈希，向下兼容 v2 读取）
const SNAPSHOT_MAGIC: &[u8; 4] = b"QJC2";
const SNAPSHOT_TRAILER: &[u8; 4] = b"END2";
const SNAPSHOT_VERSION: u32 = 3;

/// 串行保护 index.qjc.tmp 原子落盘，防连续快速改目录触发并发写临时文件冲突
static SNAPSHOT_SAVE_LOCK: Mutex<()> = Mutex::new(());

const ROOT_RECORD: u64 = 5;
const RECORD_NUM_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

// ArenaNode.flags_vol 低 8 位标志
const FLAG_DIR: u16 = 1 << 0;
const FLAG_APP: u16 = 1 << 1;
const FLAG_SYSTEM: u16 = 1 << 2;
const FLAG_CJK: u16 = 1 << 3;
const FLAG_DELETED: u16 = 1 << 4;
const FLAG_LNK: u16 = 1 << 5;
const FLAGS_MASK: u16 = 0x00FF;

const NO_OFFSET: u32 = u32::MAX;
const NO_PARENT: u32 = u32::MAX;

const MASK_HAS_CJK: u64 = 1u64 << 36;

/// 当前活跃索引后端类型（用于在状态栏直观提示 MFT 模式 vs 免权限模式）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum IndexBackend {
    WalkDir = 0,
    NtfsMft = 1,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResultSource {
    Shortcut,
    SystemTool,
    Recent,
    Indexed,
    IndexedFile,
}

#[derive(Debug, Clone)]
pub struct SearchResult {
    pub name: String,
    pub target: String,
    pub kind: ShortcutKind,
    pub group: Option<String>,
    pub source: ResultSource,
    pub score: i32,
}

/// 卷 USN Journal 断点游标（持久化进 `index.qjc`，下次启动毫秒级增量续传）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VolUsnCursor {
    vol: u8,
    journal_id: u64,
    next_usn: i64,
}

/// 极致紧凑 24 字节定长节点（单条 64B Cache Line 可装 2.6 个节点，彻底消灭 lower_arena / py_init_arena 冗余！）
#[repr(C)]
#[derive(Clone, Copy)]
struct ArenaNode {
    /// 64-bit 字符与拼音字母位掩码：单条 CPU 指令 `(node.char_mask & q_mask) == q_mask` 1ns 预筛
    char_mask: u64,
    /// 父目录在 `nodes` 数组中的下标（`NO_PARENT` 表示卷根或通过 `full_paths` 锚定的根目录/独立项）
    parent_idx: u32,
    /// `name_arena` 起始字节偏移
    name_off: u32,
    /// `py_arena` 起始字节偏移（`NO_OFFSET` 表示纯 ASCII 无拼音）；有效时指向 `[len: u16 LE][py_encoded UTF-8]`
    py_off: u32,
    /// 原始文件名 UTF-8 字节长度
    name_len: u16,
    /// 低 8 位 = flags，高 8 位 = vol_letter (如 b'C' / b'D' / 0)
    flags_vol: u16,
}

const _: () = assert!(std::mem::size_of::<ArenaNode>() == 24);

impl ArenaNode {
    #[inline]
    fn flags(self) -> u16 {
        self.flags_vol & FLAGS_MASK
    }

    #[inline]
    fn vol_letter(self) -> u8 {
        (self.flags_vol >> 8) as u8
    }

    #[inline]
    fn pack_flags_vol(flags: u16, vol: u8) -> u16 {
        (flags & FLAGS_MASK) | ((vol as u16) << 8)
    }
}

/// 单卷有序文件 FRN -> node_idx 紧凑查找表（仅 8 字节/文件，比 120 万 HashMap 省 80% 内存，二分仅 ~80ns）
struct VolFileFrns {
    vol: u8,
    rec_nums: Vec<u32>,
    node_idxs: Vec<u32>,
}

impl VolFileFrns {
    #[inline]
    fn find(&self, rec_num: u32) -> Option<u32> {
        self.rec_nums
            .binary_search(&rec_num)
            .ok()
            .map(|pos| self.node_idxs[pos])
    }
}

/// Everything 级全盘紧凑扁平内存索引库（24B 节点 + 单块连续字节池 + 仅中文按需拼音 + 零 lower/py_init 副本）
struct ArenaStore {
    nodes: Vec<ArenaNode>,
    /// 独立修改时间表（Unix 分钟精度，冷路径分离不污染热搜 L1/L2 Cache）
    mtimes: Vec<u32>,
    name_arena: Vec<u8>,
    /// 仅含中文项写入 `[py_len: u16 LE][py_encoded bytes]`，纯 ASCII 项 0 字节开销
    py_arena: Vec<u8>,
    /// 少量独立项（30 个系统工具 + 注册表/开始菜单软件）以及自定义索引根目录锚点的完整绝对路径
    full_paths: HashMap<u32, Box<str>>,
    /// 仅少量系统工具/软件存英文或拼音别名，普通文件 0 字节开销
    aliases: HashMap<u32, Box<str>>,
    /// 仅存目录的 NTFS FRN -> node_idx（占总条目 ~10%，父目录与 USN 子项 O(1) 定位）
    dir_frn_to_idx: HashMap<u64, u32>,
    /// 初始快照普通文件的分卷有序查找表（8B/文件，USN 删改重命名二分定位）
    vol_file_frns: Vec<VolFileFrns>,
    /// 运行期间 USN 新建文件或 `rec_num > u32::MAX` 极罕见溢出项的增量映射
    live_file_frn_map: HashMap<u64, u32>,
    /// 被用户选定纳入索引的根目录 FRN 集合（含整盘卷根 `make_frn_key(vol, 5)` 或具体子目录 FRN）
    allowed_root_keys: HashSet<u64>,
    /// 被排除的 NTFS 目录 FRN 集合（供 USN 实时过滤排除子树下产生的新文件）
    excluded_dir_keys: HashSet<u64>,
    /// 各 NTFS 卷最新的 USN Journal 游标（持久化进 `index.qjc`）
    vol_cursors: Vec<VolUsnCursor>,
    /// 当前索引对应的配置作用域哈希（`index_roots` + `exclude_dirs`）
    scope_hash: u64,
    /// 各 NTFS 卷独立作用域哈希（增删单盘目录时精准识别未改动卷，免重扫直接内存复用）
    vol_scope_hashes: Vec<(u8, u64)>,
    /// 非 MFT 增量监听用：小写路径 -> node 下标（仅 WalkDir 模式使用）
    walk_path_to_idx: HashMap<Box<str>, u32>,
    live_count: usize,
}

impl ArenaStore {
    fn new_empty() -> Self {
        Self {
            nodes: Vec::new(),
            mtimes: Vec::new(),
            name_arena: Vec::new(),
            py_arena: Vec::new(),
            full_paths: HashMap::new(),
            aliases: HashMap::new(),
            dir_frn_to_idx: HashMap::new(),
            vol_file_frns: Vec::new(),
            live_file_frn_map: HashMap::new(),
            allowed_root_keys: HashSet::new(),
            excluded_dir_keys: HashSet::new(),
            vol_cursors: Vec::new(),
            scope_hash: 0,
            vol_scope_hashes: Vec::new(),
            walk_path_to_idx: HashMap::new(),
            live_count: 0,
        }
    }

    #[inline]
    fn name_of(&self, n: &ArenaNode) -> &str {
        let s = n.name_off as usize;
        let e = s + n.name_len as usize;
        // SAFETY: 仅通过有效 UTF-8 &str 写入 name_arena
        unsafe { std::str::from_utf8_unchecked(&self.name_arena[s..e]) }
    }

    #[inline]
    fn py_of(&self, n: &ArenaNode) -> &str {
        if n.py_off == NO_OFFSET {
            return "";
        }
        let s = n.py_off as usize;
        if s + 2 > self.py_arena.len() {
            return "";
        }
        let len = u16::from_le_bytes([self.py_arena[s], self.py_arena[s + 1]]) as usize;
        let start = s + 2;
        let end = start + len;
        if end > self.py_arena.len() {
            return "";
        }
        // SAFETY: 仅通过有效 UTF-8 ASCII 拼音串写入 py_arena
        unsafe { std::str::from_utf8_unchecked(&self.py_arena[start..end]) }
    }

    #[inline]
    fn alias_of(&self, idx: u32) -> &str {
        self.aliases.get(&idx).map(|s| s.as_ref()).unwrap_or("")
    }

    #[inline]
    fn lookup_frn_idx(&self, key: u64) -> Option<u32> {
        if let Some(&idx) = self.dir_frn_to_idx.get(&key) {
            return Some(idx);
        }
        if let Some(&idx) = self.live_file_frn_map.get(&key) {
            return Some(idx);
        }
        let vol = (key >> 48) as u8;
        let rec = key & RECORD_NUM_MASK;
        if rec <= u32::MAX as u64 {
            let rec32 = rec as u32;
            for vf in &self.vol_file_frns {
                if vf.vol == vol {
                    return vf.find(rec32);
                }
            }
        }
        None
    }

    /// 按需沿 `parent_idx` 向上回溯拼出完整绝对路径（支持整盘卷根与自定义子目录锚点，耗时 ~150ns）
    fn reconstruct_path(&self, idx: u32) -> String {
        let n = &self.nodes[idx as usize];
        if let Some(full) = self.full_paths.get(&idx) {
            return full.to_string();
        }
        let vol = n.vol_letter();
        if vol == 0 {
            return self.name_of(n).to_string();
        }

        let mut chain: SmallVec<[u32; 24]> = SmallVec::new();
        let mut anchor_prefix: Option<&str> = None;
        let mut cur = idx;
        for _ in 0..64 {
            if let Some(full) = self.full_paths.get(&cur) {
                anchor_prefix = Some(full.as_ref());
                break;
            }
            chain.push(cur);
            let p = self.nodes[cur as usize].parent_idx;
            if p == NO_PARENT || (p as usize) >= self.nodes.len() {
                break;
            }
            cur = p;
        }

        let mut est_len = anchor_prefix.map_or(4, |s| s.len() + 2);
        for &id in &chain {
            est_len += self.nodes[id as usize].name_len as usize + 1;
        }
        let mut out = String::with_capacity(est_len + 4);
        if let Some(prefix) = anchor_prefix {
            out.push_str(prefix.trim_end_matches('\\'));
        } else {
            out.push(vol as char);
            out.push(':');
        }
        for &id in chain.iter().rev() {
            let seg = self.name_of(&self.nodes[id as usize]);
            if !seg.is_empty() {
                out.push('\\');
                out.push_str(seg);
            }
        }
        if (n.flags() & FLAG_LNK) != 0 {
            out.push_str(".lnk");
        }
        if out.len() == 2 {
            out.push('\\');
        }
        out
    }

    #[inline]
    fn append_py(&mut self, py_encoded: &str) -> u32 {
        if py_encoded.is_empty() {
            return NO_OFFSET;
        }
        let b = py_encoded.as_bytes();
        let len = b.len().min(u16::MAX as usize);
        let off = self.py_arena.len() as u32;
        self.py_arena
            .extend_from_slice(&(len as u16).to_le_bytes());
        self.py_arena.extend_from_slice(&b[..len]);
        off
    }

    #[allow(clippy::too_many_arguments)]
    fn push_node(
        &mut self,
        frn_key: u64,
        parent_idx: u32,
        vol_letter: u8,
        name: &str,
        py_encoded: &str,
        mtime_mins: u32,
        flags: u16,
        full_path: Option<String>,
        alias: Option<String>,
        register_live_file_frn: bool,
    ) -> u32 {
        let idx = self.nodes.len() as u32;
        let name_off = self.name_arena.len() as u32;
        let name_bytes = name.as_bytes();
        let name_len = name_bytes.len().min(u16::MAX as usize);
        self.name_arena.extend_from_slice(&name_bytes[..name_len]);

        let py_off = self.append_py(py_encoded);
        let alias_str = alias.as_deref().unwrap_or("");
        let has_cjk = (flags & FLAG_CJK) != 0;
        let char_mask = compute_node_mask(name, py_encoded, alias_str, has_cjk);

        self.nodes.push(ArenaNode {
            char_mask,
            parent_idx,
            name_off,
            py_off,
            name_len: name_len as u16,
            flags_vol: ArenaNode::pack_flags_vol(flags, vol_letter),
        });
        self.mtimes.push(mtime_mins);

        if let Some(fp) = full_path {
            self.full_paths.insert(idx, fp.into_boxed_str());
        }
        if let Some(al) = alias {
            if !al.is_empty() {
                self.aliases.insert(idx, al.into_boxed_str());
            }
        }
        if frn_key != 0 {
            if (flags & FLAG_DIR) != 0 {
                self.dir_frn_to_idx.insert(frn_key, idx);
            } else if register_live_file_frn {
                self.live_file_frn_map.insert(frn_key, idx);
            }
        }
        if (flags & FLAG_DELETED) == 0 {
            self.live_count += 1;
        }
        idx
    }

    fn shrink_to_fit(&mut self) {
        self.nodes.shrink_to_fit();
        self.mtimes.shrink_to_fit();
        self.name_arena.shrink_to_fit();
        self.py_arena.shrink_to_fit();
        self.dir_frn_to_idx.shrink_to_fit();
        self.live_file_frn_map.shrink_to_fit();
        for vf in &mut self.vol_file_frns {
            vf.rec_nums.shrink_to_fit();
            vf.node_idxs.shrink_to_fit();
        }
    }

    /// 注入 30 个内置 Windows 系统工具 + 注册表 App Paths + 用户程序 + 开始菜单快捷方式
    fn append_builtin_and_extra_apps(&mut self, seen_lower_paths: &mut HashSet<String>) {
        for &(name, cmd, alias) in BUILTIN_SYSTEM_TOOLS {
            let low_cmd = cmd.to_lowercase();
            if !seen_lower_paths.insert(low_cmd) {
                continue;
            }
            let has_cjk = has_non_ascii(name);
            let py_enc = if has_cjk {
                encode_pinyin(name)
            } else {
                String::new()
            };
            let mut flags = FLAG_APP | FLAG_SYSTEM;
            if has_cjk {
                flags |= FLAG_CJK;
            }
            self.push_node(
                0,
                NO_PARENT,
                0,
                name,
                &py_enc,
                0,
                flags,
                Some(cmd.to_string()),
                Some(alias.to_lowercase()),
                false,
            );
        }

        for (disp, path_str, alias_opt, is_lnk) in collect_extra_app_tuples() {
            let low_path = path_str.to_lowercase();
            if !seen_lower_paths.insert(low_path) {
                continue;
            }
            let has_cjk = has_non_ascii(&disp);
            let py_enc = if has_cjk {
                encode_pinyin(&disp)
            } else {
                String::new()
            };
            let mut flags = FLAG_APP;
            if has_cjk {
                flags |= FLAG_CJK;
            }
            if is_lnk {
                flags |= FLAG_LNK;
            }
            self.push_node(
                0,
                NO_PARENT,
                0,
                &disp,
                &py_enc,
                0,
                flags,
                Some(path_str),
                alias_opt,
                false,
            );
        }
    }

    /// 将当前紧凑索引原子持久化为 `index.qjc`（24B POD 整块顺写，50 万项仅 ~15ms）
    fn save_to_file(&self, path: &Path) -> io::Result<()> {
        let _save_guard = SNAPSHOT_SAVE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp_path = path.with_extension("qjc.tmp");
        {
            let f = File::create(&tmp_path)?;
            let mut w = BufWriter::with_capacity(256 * 1024, f);

            w.write_all(SNAPSHOT_MAGIC)?;
            w.write_all(&SNAPSHOT_VERSION.to_le_bytes())?;
            w.write_all(&self.scope_hash.to_le_bytes())?;
            w.write_all(&(self.vol_scope_hashes.len() as u32).to_le_bytes())?;
            for &(v, h) in &self.vol_scope_hashes {
                w.write_all(&[v])?;
                w.write_all(&h.to_le_bytes())?;
            }
            w.write_all(&(self.live_count as u64).to_le_bytes())?;

            // vol_cursors
            w.write_all(&(self.vol_cursors.len() as u32).to_le_bytes())?;
            for c in &self.vol_cursors {
                w.write_all(&[c.vol])?;
                w.write_all(&c.journal_id.to_le_bytes())?;
                w.write_all(&c.next_usn.to_le_bytes())?;
            }

            // allowed_root_keys
            w.write_all(&(self.allowed_root_keys.len() as u32).to_le_bytes())?;
            for &k in &self.allowed_root_keys {
                w.write_all(&k.to_le_bytes())?;
            }

            // excluded_dir_keys
            w.write_all(&(self.excluded_dir_keys.len() as u32).to_le_bytes())?;
            for &k in &self.excluded_dir_keys {
                w.write_all(&k.to_le_bytes())?;
            }

            // nodes (24B repr(C) POD bulk write)
            w.write_all(&(self.nodes.len() as u32).to_le_bytes())?;
            if !self.nodes.is_empty() {
                let bytes = unsafe {
                    std::slice::from_raw_parts(
                        self.nodes.as_ptr() as *const u8,
                        self.nodes.len() * std::mem::size_of::<ArenaNode>(),
                    )
                };
                w.write_all(bytes)?;
            }

            // mtimes (u32 bulk write)
            w.write_all(&(self.mtimes.len() as u32).to_le_bytes())?;
            if !self.mtimes.is_empty() {
                let bytes = unsafe {
                    std::slice::from_raw_parts(
                        self.mtimes.as_ptr() as *const u8,
                        self.mtimes.len() * std::mem::size_of::<u32>(),
                    )
                };
                w.write_all(bytes)?;
            }

            // name_arena & py_arena
            w.write_all(&(self.name_arena.len() as u32).to_le_bytes())?;
            w.write_all(&self.name_arena)?;
            w.write_all(&(self.py_arena.len() as u32).to_le_bytes())?;
            w.write_all(&self.py_arena)?;

            // dir_frn_to_idx
            w.write_all(&(self.dir_frn_to_idx.len() as u32).to_le_bytes())?;
            for (&k, &v) in &self.dir_frn_to_idx {
                w.write_all(&k.to_le_bytes())?;
                w.write_all(&v.to_le_bytes())?;
            }

            // vol_file_frns
            w.write_all(&(self.vol_file_frns.len() as u32).to_le_bytes())?;
            for vf in &self.vol_file_frns {
                w.write_all(&[vf.vol])?;
                w.write_all(&(vf.rec_nums.len() as u32).to_le_bytes())?;
                if !vf.rec_nums.is_empty() {
                    let rb = unsafe {
                        std::slice::from_raw_parts(
                            vf.rec_nums.as_ptr() as *const u8,
                            vf.rec_nums.len() * 4,
                        )
                    };
                    let ib = unsafe {
                        std::slice::from_raw_parts(
                            vf.node_idxs.as_ptr() as *const u8,
                            vf.node_idxs.len() * 4,
                        )
                    };
                    w.write_all(rb)?;
                    w.write_all(ib)?;
                }
            }

            // live_file_frn_map
            w.write_all(&(self.live_file_frn_map.len() as u32).to_le_bytes())?;
            for (&k, &v) in &self.live_file_frn_map {
                w.write_all(&k.to_le_bytes())?;
                w.write_all(&v.to_le_bytes())?;
            }

            // full_paths
            w.write_all(&(self.full_paths.len() as u32).to_le_bytes())?;
            for (&idx, s) in &self.full_paths {
                let b = s.as_bytes();
                w.write_all(&idx.to_le_bytes())?;
                w.write_all(&(b.len() as u32).to_le_bytes())?;
                w.write_all(b)?;
            }

            // aliases
            w.write_all(&(self.aliases.len() as u32).to_le_bytes())?;
            for (&idx, s) in &self.aliases {
                let b = s.as_bytes();
                w.write_all(&idx.to_le_bytes())?;
                w.write_all(&(b.len() as u32).to_le_bytes())?;
                w.write_all(b)?;
            }

            w.write_all(SNAPSHOT_TRAILER)?;
            w.flush()?;
        }

        let src_w = to_wide(&tmp_path.to_string_lossy());
        let dst_w = to_wide(&path.to_string_lossy());
        let moved = unsafe {
            MoveFileExW(
                PCWSTR(src_w.as_ptr()),
                PCWSTR(dst_w.as_ptr()),
                MOVEFILE_REPLACE_EXISTING,
            )
            .is_ok()
        };
        if !moved {
            let _ = fs::remove_file(path);
            fs::rename(&tmp_path, path)?;
        }
        Ok(())
    }

    /// 极速加载本地 `index.qjc` 快照（兼容 v2/v3；若配置作用域变更或文件损坏自动返回 None 触发重扫）
    fn load_from_file(
        path: &Path,
        expected_scope_hash: u64,
        fallback_vol_hashes: &[(u8, u64)],
    ) -> Option<Self> {
        let f = File::open(path).ok()?;
        let mut r = BufReader::with_capacity(256 * 1024, f);

        let mut magic = [0u8; 4];
        r.read_exact(&mut magic).ok()?;
        if &magic != SNAPSHOT_MAGIC {
            return None;
        }
        let version = read_u32(&mut r)?;
        if version != 2 && version != SNAPSHOT_VERSION {
            return None;
        }
        let scope_hash = read_u64(&mut r)?;
        if scope_hash != expected_scope_hash {
            return None;
        }
        let vol_scope_hashes = if version >= 3 {
            let vsh_len = read_u32(&mut r)? as usize;
            if vsh_len > 64 {
                return None;
            }
            let mut vsh = Vec::with_capacity(vsh_len);
            for _ in 0..vsh_len {
                let mut vb = [0u8; 1];
                r.read_exact(&mut vb).ok()?;
                let vh = read_u64(&mut r)?;
                vsh.push((vb[0], vh));
            }
            vsh
        } else {
            fallback_vol_hashes.to_vec()
        };
        let live_count = read_u64(&mut r)? as usize;

        // vol_cursors
        let cursors_len = read_u32(&mut r)? as usize;
        if cursors_len > 64 {
            return None;
        }
        let mut vol_cursors = Vec::with_capacity(cursors_len);
        for _ in 0..cursors_len {
            let mut vb = [0u8; 1];
            r.read_exact(&mut vb).ok()?;
            let jid = read_u64(&mut r)?;
            let usn = read_i64(&mut r)?;
            vol_cursors.push(VolUsnCursor {
                vol: vb[0],
                journal_id: jid,
                next_usn: usn,
            });
        }

        // allowed_root_keys
        let allowed_len = read_u32(&mut r)? as usize;
        if allowed_len > 100_000 {
            return None;
        }
        let mut allowed_root_keys = HashSet::with_capacity(allowed_len);
        for _ in 0..allowed_len {
            allowed_root_keys.insert(read_u64(&mut r)?);
        }

        // excluded_dir_keys
        let excl_len = read_u32(&mut r)? as usize;
        if excl_len > 5_000_000 {
            return None;
        }
        let mut excluded_dir_keys = HashSet::with_capacity(excl_len);
        for _ in 0..excl_len {
            excluded_dir_keys.insert(read_u64(&mut r)?);
        }

        // nodes
        let nodes_len = read_u32(&mut r)? as usize;
        if nodes_len > 20_000_000 {
            return None;
        }
        let mut nodes = vec![
            ArenaNode {
                char_mask: 0,
                parent_idx: NO_PARENT,
                name_off: 0,
                py_off: NO_OFFSET,
                name_len: 0,
                flags_vol: 0,
            };
            nodes_len
        ];
        if nodes_len > 0 {
            let bytes = unsafe {
                std::slice::from_raw_parts_mut(
                    nodes.as_mut_ptr() as *mut u8,
                    nodes_len * std::mem::size_of::<ArenaNode>(),
                )
            };
            r.read_exact(bytes).ok()?;
        }

        // mtimes
        let mtimes_len = read_u32(&mut r)? as usize;
        if mtimes_len != nodes_len {
            return None;
        }
        let mut mtimes = vec![0u32; mtimes_len];
        if mtimes_len > 0 {
            let bytes = unsafe {
                std::slice::from_raw_parts_mut(mtimes.as_mut_ptr() as *mut u8, mtimes_len * 4)
            };
            r.read_exact(bytes).ok()?;
        }

        // name_arena & py_arena
        let name_len = read_u32(&mut r)? as usize;
        if name_len > 1024 * 1024 * 1024 {
            return None;
        }
        let mut name_arena = vec![0u8; name_len];
        r.read_exact(&mut name_arena).ok()?;

        let py_len = read_u32(&mut r)? as usize;
        if py_len > 512 * 1024 * 1024 {
            return None;
        }
        let mut py_arena = vec![0u8; py_len];
        r.read_exact(&mut py_arena).ok()?;

        // dir_frn_to_idx
        let dir_len = read_u32(&mut r)? as usize;
        if dir_len > 10_000_000 {
            return None;
        }
        let mut dir_frn_to_idx = HashMap::with_capacity(dir_len);
        for _ in 0..dir_len {
            let k = read_u64(&mut r)?;
            let v = read_u32(&mut r)?;
            dir_frn_to_idx.insert(k, v);
        }

        // vol_file_frns
        let vf_cnt = read_u32(&mut r)? as usize;
        if vf_cnt > 64 {
            return None;
        }
        let mut vol_file_frns = Vec::with_capacity(vf_cnt);
        for _ in 0..vf_cnt {
            let mut vb = [0u8; 1];
            r.read_exact(&mut vb).ok()?;
            let flen = read_u32(&mut r)? as usize;
            if flen > 20_000_000 {
                return None;
            }
            let mut rec_nums = vec![0u32; flen];
            let mut node_idxs = vec![0u32; flen];
            if flen > 0 {
                let rb = unsafe {
                    std::slice::from_raw_parts_mut(rec_nums.as_mut_ptr() as *mut u8, flen * 4)
                };
                let ib = unsafe {
                    std::slice::from_raw_parts_mut(node_idxs.as_mut_ptr() as *mut u8, flen * 4)
                };
                r.read_exact(rb).ok()?;
                r.read_exact(ib).ok()?;
            }
            vol_file_frns.push(VolFileFrns {
                vol: vb[0],
                rec_nums,
                node_idxs,
            });
        }

        // live_file_frn_map
        let live_map_len = read_u32(&mut r)? as usize;
        if live_map_len > 10_000_000 {
            return None;
        }
        let mut live_file_frn_map = HashMap::with_capacity(live_map_len);
        for _ in 0..live_map_len {
            let k = read_u64(&mut r)?;
            let v = read_u32(&mut r)?;
            live_file_frn_map.insert(k, v);
        }

        // full_paths
        let fp_len = read_u32(&mut r)? as usize;
        if fp_len > 2_000_000 {
            return None;
        }
        let mut full_paths = HashMap::with_capacity(fp_len);
        for _ in 0..fp_len {
            let idx = read_u32(&mut r)?;
            let slen = read_u32(&mut r)? as usize;
            if slen > 65536 {
                return None;
            }
            let mut buf = vec![0u8; slen];
            r.read_exact(&mut buf).ok()?;
            let s = String::from_utf8(buf).ok()?;
            full_paths.insert(idx, s.into_boxed_str());
        }

        // aliases
        let al_len = read_u32(&mut r)? as usize;
        if al_len > 2_000_000 {
            return None;
        }
        let mut aliases = HashMap::with_capacity(al_len);
        for _ in 0..al_len {
            let idx = read_u32(&mut r)?;
            let slen = read_u32(&mut r)? as usize;
            if slen > 65536 {
                return None;
            }
            let mut buf = vec![0u8; slen];
            r.read_exact(&mut buf).ok()?;
            let s = String::from_utf8(buf).ok()?;
            aliases.insert(idx, s.into_boxed_str());
        }

        let mut trailer = [0u8; 4];
        r.read_exact(&mut trailer).ok()?;
        if &trailer != SNAPSHOT_TRAILER {
            return None;
        }

        // 完整内存安全校验：整块验证 name_arena UTF-8、每个节点字符边界/拼音 UTF-8 与索引上限，彻底杜绝损坏缓存引发 UB
        let name_arena_str = std::str::from_utf8(&name_arena).ok()?;
        let n_nodes = nodes.len();
        for n in &nodes {
            if n.parent_idx != NO_PARENT && (n.parent_idx as usize) >= n_nodes {
                return None;
            }
            let ns = n.name_off as usize;
            let ne = ns.checked_add(n.name_len as usize)?;
            if ne > name_arena.len()
                || !name_arena_str.is_char_boundary(ns)
                || !name_arena_str.is_char_boundary(ne)
            {
                return None;
            }
            if n.py_off != NO_OFFSET {
                let ps = n.py_off as usize;
                if ps + 2 > py_arena.len() {
                    return None;
                }
                let pl = u16::from_le_bytes([py_arena[ps], py_arena[ps + 1]]) as usize;
                let pe = ps.checked_add(2)?.checked_add(pl)?;
                if pe > py_arena.len() || std::str::from_utf8(&py_arena[ps + 2..pe]).is_err() {
                    return None;
                }
            }
        }
        if dir_frn_to_idx.values().any(|&i| (i as usize) >= n_nodes)
            || live_file_frn_map.values().any(|&i| (i as usize) >= n_nodes)
            || vol_file_frns
                .iter()
                .any(|vf| vf.node_idxs.iter().any(|&i| (i as usize) >= n_nodes))
        {
            return None;
        }

        Some(Self {
            nodes,
            mtimes,
            name_arena,
            py_arena,
            full_paths,
            aliases,
            dir_frn_to_idx,
            vol_file_frns,
            live_file_frn_map,
            allowed_root_keys,
            excluded_dir_keys,
            vol_cursors,
            scope_hash,
            vol_scope_hashes,
            walk_path_to_idx: HashMap::new(),
            live_count,
        })
    }
}

#[inline]
fn read_u32(r: &mut impl Read) -> Option<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).ok()?;
    Some(u32::from_le_bytes(b))
}

#[inline]
fn read_u64(r: &mut impl Read) -> Option<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b).ok()?;
    Some(u64::from_le_bytes(b))
}

#[inline]
fn read_i64(r: &mut impl Read) -> Option<i64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b).ok()?;
    Some(i64::from_le_bytes(b))
}

fn trim_working_set() {
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

pub fn snapshot_cache_path() -> PathBuf {
    AppConfig::data_dir().join("index.qjc")
}

/// FNV-1a 计算当前配置索引作用域哈希（用户增删 `index_roots` / `exclude_dirs` 后自动失效旧缓存）
pub fn compute_scope_hash(cfg: &AppConfig) -> u64 {
    let mut roots: Vec<String> = cfg
        .index_roots
        .iter()
        .map(|s| normalize_root_display(s).to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    roots.sort();
    roots.dedup();

    let mut excludes: Vec<String> = cfg
        .exclude_dirs
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    excludes.sort();
    excludes.dedup();

    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let feed = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= b as u64;
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    feed(&mut h, b"SCOPE_V2:");
    for r in &roots {
        feed(&mut h, r.as_bytes());
        feed(&mut h, &[0]);
    }
    feed(&mut h, &[0xFF]);
    for e in &excludes {
        feed(&mut h, e.as_bytes());
        feed(&mut h, &[0]);
    }
    h
}

/// 计算每个活跃 NTFS 卷的独立作用域哈希：用于增删单盘目录时精准复用未改动磁盘（如慢盘 D:）的内存索引
pub fn compute_vol_scope_hashes(cfg: &AppConfig) -> Vec<(u8, u64)> {
    let mut excludes: Vec<String> = cfg
        .exclude_dirs
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    excludes.sort();
    excludes.dedup();

    let parsed = parse_index_roots(&cfg.index_roots);
    let mut by_vol: HashMap<u8, Vec<String>> = HashMap::new();
    if parsed.is_empty() {
        for drv in crate::win32_bridge::list_fixed_ntfs_drives() {
            if let Some(b) = drv.as_bytes().first().copied() {
                let vol = b.to_ascii_uppercase();
                by_vol
                    .entry(vol)
                    .or_default()
                    .push(format!("{}:\\", (vol as char).to_ascii_lowercase()));
            }
        }
    } else {
        for pr in &parsed {
            by_vol
                .entry(pr.vol)
                .or_default()
                .push(normalize_root_display(&pr.display_path).to_lowercase());
        }
    }

    let mut out: Vec<(u8, u64)> = Vec::with_capacity(by_vol.len());
    for (vol, mut roots) in by_vol {
        roots.sort();
        roots.dedup();
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let feed = |h: &mut u64, bytes: &[u8]| {
            for &b in bytes {
                *h ^= b as u64;
                *h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        feed(&mut h, b"VOL_SCOPE_V1:");
        feed(&mut h, &[vol, 0]);
        for r in &roots {
            feed(&mut h, r.as_bytes());
            feed(&mut h, &[0]);
        }
        feed(&mut h, &[0xFF]);
        for e in &excludes {
            feed(&mut h, e.as_bytes());
            feed(&mut h, &[0]);
        }
        out.push((vol, h));
    }
    out.sort_by_key(|&(v, _)| v);
    out
}

/// 统一规范化索引根目录展示格式（统一反斜杠、盘符大写带 `:\`，子目录去尾斜杠）
pub fn normalize_root_display(raw: &str) -> String {
    let t = raw.trim().trim_matches('"').replace('/', "\\");
    let b = t.as_bytes();
    if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        format!("{}:\\", (b[0] as char).to_ascii_uppercase())
    } else if b.len() == 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
        format!("{}:\\", (b[0] as char).to_ascii_uppercase())
    } else {
        t.trim_end_matches('\\').to_string()
    }
}

#[inline]
fn has_non_ascii(s: &str) -> bool {
    s.bytes().any(|b| b >= 0x80)
}

#[inline]
fn ascii_bit(b: u8) -> u64 {
    match b {
        b'a'..=b'z' => 1u64 << (b - b'a'),
        b'A'..=b'Z' => 1u64 << (b - b'A'),
        b'0'..=b'9' => 1u64 << (26 + (b - b'0')),
        _ => 0,
    }
}

#[inline]
fn compute_node_mask(name: &str, py_encoded: &str, alias: &str, has_cjk: bool) -> u64 {
    let mut m = if has_cjk { MASK_HAS_CJK } else { 0 };
    for &b in name.as_bytes() {
        m |= ascii_bit(b);
    }
    for &b in py_encoded.as_bytes() {
        m |= ascii_bit(b);
    }
    for &b in alias.as_bytes() {
        m |= ascii_bit(b);
    }
    m
}

#[inline]
fn compute_query_mask(q_chars: &[char]) -> u64 {
    let mut m = 0u64;
    for &ch in q_chars {
        if ch.is_ascii() {
            m |= ascii_bit(ch as u8);
        } else {
            m |= MASK_HAS_CJK;
        }
    }
    m
}

#[inline]
fn make_frn_key(vol: u8, rec_num: u64) -> u64 {
    ((vol as u64) << 48) | (rec_num & RECORD_NUM_MASK)
}

#[inline]
fn to_lower_into(src: &str, dst: &mut String) {
    dst.clear();
    if src.is_ascii() {
        dst.reserve(src.len());
        // SAFETY: 仅把 ASCII A-Z 映射为 a-z，必然保持合法 UTF-8
        let buf = unsafe { dst.as_mut_vec() };
        for &b in src.as_bytes() {
            buf.push(b.to_ascii_lowercase());
        }
    } else {
        for ch in src.chars() {
            if ch.is_ascii() {
                dst.push(ch.to_ascii_lowercase());
            } else {
                for lc in ch.to_lowercase() {
                    dst.push(lc);
                }
            }
        }
    }
}

#[inline]
fn eq_ignore_ascii_ext(name: &str, ext: &str) -> bool {
    let nb = name.as_bytes();
    let eb = ext.as_bytes();
    nb.len() >= eb.len() && nb[nb.len() - eb.len()..].eq_ignore_ascii_case(eb)
}

/// 将字符串编码为紧凑的多音字音节串（例如："智能" -> "zhi|neng"；"重庆" -> "chong/zhong|qing"）
pub fn encode_pinyin(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len() * 2);

    for ch in text.chars() {
        if let Some(multi) = ch.to_pinyin_multi() {
            let mut syls: SmallVec<[&str; 4]> = SmallVec::new();
            for py in multi {
                let p = py.plain();
                if !syls.contains(&p) {
                    syls.push(p);
                }
            }
            if !syls.is_empty() {
                if !encoded.is_empty() {
                    encoded.push('|');
                }
                for (i, s) in syls.iter().enumerate() {
                    if i > 0 {
                        encoded.push('/');
                    }
                    encoded.push_str(s);
                }
            }
        } else if ch.is_ascii_alphanumeric() {
            let lc = ch.to_ascii_lowercase();
            if !encoded.is_empty() {
                encoded.push('|');
            }
            encoded.push(lc);
        }
    }
    encoded
}

fn clean_query_to_chars(raw_query: &str) -> Vec<char> {
    raw_query
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || (!c.is_ascii() && c.to_pinyin_multi().is_some()))
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// 音节级中文拼音匹配引擎（完整支持：全拼、简拼、声母混拼、多音字、输入法未上屏预测如 zheng'ma / zheng ma / zhma / zhengm / 正m）
pub fn match_pinyin_query(raw_query: &str, name_lower: &str, py_encoded: &str) -> Option<i32> {
    let q_chars = clean_query_to_chars(raw_query);
    match_pinyin_query_chars(&q_chars, name_lower, py_encoded)
}

/// 零分配快速预筛版拼音匹配
fn match_pinyin_query_chars(q_chars: &[char], name_lower: &str, py_encoded: &str) -> Option<i32> {
    if q_chars.is_empty() || py_encoded.is_empty() {
        return None;
    }
    let py_bytes = py_encoded.as_bytes();

    if q_chars.len() == 1 && q_chars[0].is_ascii() {
        let target_b = q_chars[0] as u8;
        if memchr::memchr(target_b, py_bytes).is_none() {
            return None;
        }
        let mut slot_idx = 0usize;
        for slot in py_encoded.split('|') {
            if slot
                .split('/')
                .any(|alt| alt.as_bytes().first().copied() == Some(target_b))
            {
                let mut score = 1100 + 12;
                if slot_idx == 0 {
                    score += 320;
                    if memchr::memchr(b'|', py_bytes).is_none() {
                        score += 260;
                    }
                } else {
                    score -= (slot_idx as i32) * 18;
                }
                return Some(score);
            }
            slot_idx += 1;
        }
        return None;
    }

    let mut has_non_ascii_q = false;
    for &qc in q_chars {
        if qc.is_ascii() {
            if memchr::memchr(qc as u8, py_bytes).is_none() {
                return None;
            }
        } else {
            has_non_ascii_q = true;
            if !name_lower.contains(qc) {
                return None;
            }
        }
    }

    let orig_chars: SmallVec<[char; 24]> = if has_non_ascii_q {
        name_lower
            .chars()
            .filter(|c| c.to_pinyin_multi().is_some() || c.is_ascii_alphanumeric())
            .collect()
    } else {
        SmallVec::new()
    };
    let slots: SmallVec<[&str; 24]> = py_encoded.split('|').collect();
    if slots.is_empty() {
        return None;
    }

    let mut best_score: Option<i32> = None;
    for start in 0..slots.len() {
        if let Some(matched_slots) = match_from_slot(q_chars, 0, &slots, &orig_chars, start, 0) {
            let mut score = 1100;
            if start == 0 {
                score += 320;
            } else {
                score -= (start as i32) * 18;
            }
            if start == 0 && matched_slots == slots.len() {
                score += 260;
            }
            score += (q_chars.len() as i32 * 12).min(180);
            best_score = Some(best_score.map_or(score, |b| b.max(score)));
        }
    }

    best_score
}

fn match_from_slot(
    q: &[char],
    qi: usize,
    slots: &[&str],
    orig_chars: &[char],
    si: usize,
    depth: usize,
) -> Option<usize> {
    if qi >= q.len() {
        return Some(depth);
    }
    if si >= slots.len() || depth > 24 {
        return None;
    }

    if si < orig_chars.len() && !q[qi].is_ascii() {
        if q[qi] == orig_chars[si] {
            return match_from_slot(q, qi + 1, slots, orig_chars, si + 1, depth + 1);
        }
        return None;
    }

    let rem_len = q.len() - qi;
    let mut best: Option<usize> = None;

    for alt in slots[si].split('/') {
        let alt_bytes = alt.as_bytes();
        if alt_bytes.is_empty() {
            continue;
        }
        if !q[qi].is_ascii() || (q[qi] as u8) != alt_bytes[0] {
            continue;
        }

        let max_l = alt_bytes.len().min(rem_len);
        let mut lcp = 0usize;
        while lcp < max_l && q[qi + lcp].is_ascii() && (q[qi + lcp] as u8) == alt_bytes[lcp] {
            lcp += 1;
        }

        if lcp == rem_len {
            let candidate = depth + 1;
            best = Some(best.map_or(candidate, |b| b.max(candidate)));
            continue;
        }

        if lcp == alt_bytes.len() {
            if let Some(res) = match_from_slot(q, qi + lcp, slots, orig_chars, si + 1, depth + 1) {
                best = Some(best.map_or(res, |b| b.max(res)));
            }
        }

        if lcp >= 2
            && alt_bytes.len() >= 2
            && alt_bytes[1] == b'h'
            && matches!(alt_bytes[0], b'z' | b'c' | b's')
        {
            if let Some(res) = match_from_slot(q, qi + 2, slots, orig_chars, si + 1, depth + 1) {
                best = Some(best.map_or(res, |b| b.max(res)));
            }
        }

        if lcp >= 1 {
            if let Some(res) = match_from_slot(q, qi + 1, slots, orig_chars, si + 1, depth + 1) {
                best = Some(best.map_or(res, |b| b.max(res)));
            }
        }
    }

    best
}

/// 零内存分配多音字首字母子序列匹配（直接扫描 `py_encoded`，彻底省掉 `py_init_arena`）
#[inline]
fn is_py_initial_subsequence(needle: &str, py_encoded: &str) -> bool {
    let nb = needle.as_bytes();
    if nb.len() < 2 || !needle.is_ascii() || py_encoded.is_empty() {
        return false;
    }
    let mut ni = 0usize;
    for slot in py_encoded.split('|') {
        if slot
            .split('/')
            .any(|alt| alt.as_bytes().first().copied() == Some(nb[ni]))
        {
            ni += 1;
            if ni == nb.len() {
                return true;
            }
        }
    }
    false
}

const BUILTIN_SYSTEM_TOOLS: &[(&str, &str, &str)] = &[
    ("控制面板", "control.exe", "control kzmb panel"),
    ("计算器", "calc.exe", "calc calculator jsq"),
    ("网络和 Internet 设置", "ms-settings:network", "network wifi wl wangluo internet"),
    ("网络连接 (适配器)", "ncpa.cpl", "ncpa adapter wllj spq network"),
    ("Windows 设置", "ms-settings:", "settings sz xtsz system"),
    ("设备管理器", "devmgmt.msc", "devmgmt device sbglq com port"),
    ("任务管理器", "taskmgr.exe", "taskmgr task rwglq cpu"),
    ("服务 (Services)", "services.msc", "services fw fuwu"),
    ("命令提示符 (CMD)", "cmd.exe", "cmd console mltsf terminal"),
    ("PowerShell 终端", "powershell.exe", "powershell pwsh ps zd terminal"),
    ("注册表编辑器", "regedit.exe", "regedit reg zcb"),
    ("系统信息", "msinfo32.exe", "msinfo xtxx sysinfo"),
    ("磁盘管理", "diskmgmt.msc", "diskmgmt disk cpgl"),
    ("程序和功能 (卸载)", "appwiz.cpl", "appwiz uninstall xz cx"),
    ("远程桌面连接", "mstsc.exe", "mstsc rdp yczm remote"),
    ("记事本", "notepad.exe", "notepad jsb txt"),
    ("画图", "mspaint.exe", "mspaint paint ht"),
    ("截图工具", "ms-screenclip:", "snip screenshot jt jietu"),
    ("蓝牙和设备", "ms-settings:bluetooth", "bluetooth bt ly"),
    ("声音设置", "mmsys.cpl", "sound audio sy shengyin"),
    ("显示设置", "ms-settings:display", "display screen xs xianshi"),
    ("环境变量", "rundll32.exe sysdm.cpl,EditEnvironmentVariables", "env path hjbl"),
    ("Windows 防火墙", "firewall.cpl", "firewall fhq"),
    ("电源选项", "powercfg.cpl", "power battery dy dianyuan"),
    ("事件查看器", "eventvwr.msc", "eventvwr log sjckq"),
    ("资源监视器", "resmon.exe", "resmon zyjsq monitor"),
    ("组策略编辑器", "gpedit.msc", "gpedit zcl policy"),
    ("代理与 VPN 设置", "ms-settings:network-proxy", "proxy vpn dl daili"),
    ("回收站", "shell:RecycleBinFolder", "recycle trash hsz"),
    ("此电脑", "shell:MyComputerFolder", "thispc computer cdn"),
];

/// 仅跳过系统隐藏占位文件（`desktop.ini`/`thumbs.db`），自定义范围内的全部真实文件（含 `.log`/`.dll`/`.pptx` 等）100% 保留！
#[inline]
fn is_os_placeholder_file(name: &str) -> bool {
    name.eq_ignore_ascii_case("desktop.ini") || name.eq_ignore_ascii_case("thumbs.db")
}

fn is_junk_lnk(name: &str) -> bool {
    let low = name.to_lowercase();
    low.contains("uninstall")
        || low.contains("卸载")
        || low.contains("解除安装")
        || low.contains("readme")
        || low.contains("help")
        || low.contains("license")
}

#[inline]
fn is_app_ext_fast(name: &str) -> bool {
    eq_ignore_ascii_ext(name, ".lnk")
        || eq_ignore_ascii_ext(name, ".exe")
        || eq_ignore_ascii_ext(name, ".bat")
        || eq_ignore_ascii_ext(name, ".cmd")
}

fn collect_extra_app_tuples() -> Vec<(String, String, Option<String>, bool)> {
    let mut apps = Vec::new();

    for (disp, exe_path) in crate::win32_bridge::list_registered_app_paths() {
        let name_lower = disp.to_lowercase();
        if name_lower.contains("unins") || name_lower.contains("setup") {
            continue;
        }
        apps.push((disp, exe_path, Some(name_lower), false));
    }

    let mut start_dirs = vec![PathBuf::from(
        r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs",
    )];
    if let Ok(up) = std::env::var("USERPROFILE") {
        start_dirs.push(PathBuf::from(format!(
            r"{}\AppData\Roaming\Microsoft\Windows\Start Menu\Programs",
            up
        )));
    }
    for sdir in start_dirs {
        if !sdir.exists() {
            continue;
        }
        for dent in WalkDir::new(&sdir)
            .max_depth(4)
            .follow_links(false)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if !dent.file_type().is_file() {
                continue;
            }
            let fname = dent.file_name().to_string_lossy();
            if eq_ignore_ascii_ext(&fname, ".lnk") && !is_junk_lnk(&fname) {
                let disp = fname[..fname.len() - 4].trim().to_string();
                if !disp.is_empty() {
                    let path_str = dent.path().to_string_lossy().to_string();
                    apps.push((disp, path_str, None, true));
                }
            }
        }
    }

    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let prog_dir = PathBuf::from(local).join("Programs");
        if prog_dir.exists() {
            for dent in WalkDir::new(&prog_dir)
                .max_depth(2)
                .follow_links(false)
                .into_iter()
                .filter_map(|e| e.ok())
            {
                if dent.file_type().is_file() {
                    let fname = dent.file_name().to_string_lossy();
                    let low = fname.to_lowercase();
                    if low.ends_with(".exe")
                        && !low.contains("unins")
                        && !low.contains("update")
                        && !low.contains("crash")
                        && !low.contains("helper")
                    {
                        let disp = fname[..fname.len() - 4].to_string();
                        let path_str = dent.path().to_string_lossy().to_string();
                        let alias = disp.to_lowercase();
                        apps.push((disp, path_str, Some(alias), false));
                    }
                }
            }
        }
    }

    apps
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkerMode {
    StartOrResume,
    UpdateScope,
    ForceFull,
}

fn notify_index_updated(
    tx_ref: &Arc<RwLock<Option<flume::Sender<crate::win32_bridge::AppEvent>>>>,
) {
    if let Ok(guard) = tx_ref.read() {
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send(crate::win32_bridge::AppEvent::IndexUpdated);
        }
    }
}

pub struct FileIndex {
    store: Arc<RwLock<ArenaStore>>,
    is_scanning: Arc<AtomicBool>,
    backend: Arc<AtomicU8>,
    mft_listener_active: Arc<AtomicBool>,
    /// 会话代次计数器：触发重建时自增并取消旧管道阻塞读，杜绝僵尸监听线程
    session_gen: Arc<AtomicU64>,
    active_pipe_handle: Arc<AtomicIsize>,
    snapshot_dirty: Arc<AtomicBool>,
    event_tx: Arc<RwLock<Option<flume::Sender<crate::win32_bridge::AppEvent>>>>,
}

impl Clone for FileIndex {
    fn clone(&self) -> Self {
        Self {
            store: Arc::clone(&self.store),
            is_scanning: Arc::clone(&self.is_scanning),
            backend: Arc::clone(&self.backend),
            mft_listener_active: Arc::clone(&self.mft_listener_active),
            session_gen: Arc::clone(&self.session_gen),
            active_pipe_handle: Arc::clone(&self.active_pipe_handle),
            snapshot_dirty: Arc::clone(&self.snapshot_dirty),
            event_tx: Arc::clone(&self.event_tx),
        }
    }
}

impl FileIndex {
    pub fn new() -> Self {
        let mut init = ArenaStore::new_empty();
        let mut seen = HashSet::new();
        init.append_builtin_and_extra_apps(&mut seen);
        Self {
            store: Arc::new(RwLock::new(init)),
            is_scanning: Arc::new(AtomicBool::new(false)),
            backend: Arc::new(AtomicU8::new(IndexBackend::WalkDir as u8)),
            mft_listener_active: Arc::new(AtomicBool::new(false)),
            session_gen: Arc::new(AtomicU64::new(0)),
            active_pipe_handle: Arc::new(AtomicIsize::new(0)),
            snapshot_dirty: Arc::new(AtomicBool::new(false)),
            event_tx: Arc::new(RwLock::new(None)),
        }
    }

    pub fn set_event_tx(&self, tx: flume::Sender<crate::win32_bridge::AppEvent>) {
        if let Ok(mut guard) = self.event_tx.write() {
            *guard = Some(tx);
        }
    }

    pub fn count(&self) -> usize {
        self.store.read().map(|s| s.live_count).unwrap_or(0)
    }

    pub fn is_scanning(&self) -> bool {
        self.is_scanning.load(Ordering::Relaxed)
    }

    pub fn backend(&self) -> IndexBackend {
        if self.backend.load(Ordering::Relaxed) == IndexBackend::NtfsMft as u8 {
            IndexBackend::NtfsMft
        } else {
            IndexBackend::WalkDir
        }
    }

    /// 程序正常退出时若 USN 有增量脏变更，静默落盘最新 `index.qjc` 保证下次启动游标最新
    pub fn flush_snapshot_if_dirty(&self) {
        if !self.snapshot_dirty.swap(false, Ordering::SeqCst) {
            return;
        }
        if self.backend() != IndexBackend::NtfsMft {
            return;
        }
        let cache_path = snapshot_cache_path();
        if let Ok(guard) = self.store.read() {
            if !guard.vol_cursors.is_empty() && !guard.nodes.is_empty() {
                let _ = guard.save_to_file(&cache_path);
            }
        }
    }

    /// 冷/热启动智能初始化：
    /// 1. 先尝试 30~60ms 加载 `index.qjc` 快照立刻可搜，并走 `CMD_RESUME_USN (0x02)` 拉取关机期间增量；
    /// 2. 若无缓存/配置范围已变更/USN 游标过期，自动按需单遍裸读 `$MFT` 冷扫并写盘 `index.qjc`；
    /// 3. 若未安装 `QuickJumpMft` 服务，无缝降级为免权限 `WalkDir`。
    pub fn start_or_resume_async(&self, cfg: &AppConfig) {
        self.launch_index_worker(cfg, WorkerMode::StartOrResume);
    }

    /// 增删自定义索引目录后触发：仅重扫作用域实际发生变化的 NTFS 卷，未改动磁盘直接内存复用（0 磁盘 I/O）！
    pub fn update_scope_async(&self, cfg: &AppConfig) {
        self.launch_index_worker(cfg, WorkerMode::UpdateScope);
    }

    /// 手动点击「重建索引」触发：强制全新扫描所有已配置卷并刷新 `index.qjc`
    pub fn rebuild_async(&self, cfg: &AppConfig) {
        self.launch_index_worker(cfg, WorkerMode::ForceFull);
    }

    fn launch_index_worker(&self, cfg: &AppConfig, mode: WorkerMode) {
        let my_gen = self.session_gen.fetch_add(1, Ordering::SeqCst) + 1;
        if mode != WorkerMode::StartOrResume {
            self.is_scanning.store(true, Ordering::SeqCst);
        }
        // 唤醒并中止旧会话的阻塞 ReadFile
        let old_h = self.active_pipe_handle.swap(0, Ordering::SeqCst);
        if old_h != 0 {
            unsafe {
                let _ = CancelIoEx(HANDLE(old_h as *mut _), None);
            }
        }

        let cfg_clone = cfg.clone();
        let store_ref = Arc::clone(&self.store);
        let scanning_ref = Arc::clone(&self.is_scanning);
        let backend_ref = Arc::clone(&self.backend);
        let mft_active_ref = Arc::clone(&self.mft_listener_active);
        let gen_ref = Arc::clone(&self.session_gen);
        let pipe_slot_ref = Arc::clone(&self.active_pipe_handle);
        let dirty_ref = Arc::clone(&self.snapshot_dirty);
        let event_tx_ref = Arc::clone(&self.event_tx);

        std::thread::spawn(move || {
            let scope_hash = compute_scope_hash(&cfg_clone);
            let new_vol_hashes = compute_vol_scope_hashes(&cfg_clone);
            let cache_path = snapshot_cache_path();

            // 1. 启动/热恢复阶段：先毫秒级加载本地 `index.qjc` 快照让用户立刻可搜！
            let mut resumed_cursors: Option<Vec<VolUsnCursor>> = None;
            let mut retained_vols: HashSet<u8> = HashSet::new();
            let mut scan_vols_opt: Option<Vec<u8>> = None;

            if mode == WorkerMode::StartOrResume {
                if let Some(cached) =
                    ArenaStore::load_from_file(&cache_path, scope_hash, &new_vol_hashes)
                {
                    if !cached.vol_cursors.is_empty() && !cached.nodes.is_empty() {
                        let cursors = cached.vol_cursors.clone();
                        if let Ok(mut guard) = store_ref.write() {
                            *guard = cached;
                        }
                        backend_ref.store(IndexBackend::NtfsMft as u8, Ordering::SeqCst);
                        scanning_ref.store(false, Ordering::SeqCst);
                        notify_index_updated(&event_tx_ref);
                        resumed_cursors = Some(cursors);
                    }
                }
                if resumed_cursors.is_none() && !cfg_clone.index_roots.is_empty() {
                    scan_vols_opt = Some(new_vol_hashes.iter().map(|&(v, _)| v).collect());
                }
            } else if mode == WorkerMode::UpdateScope {
                // 按卷差分：对比当前内存中 MFT 索引的各卷作用域哈希，未改动磁盘直接内存复用！
                let mut diff_ready = false;
                if backend_ref.load(Ordering::Relaxed) == IndexBackend::NtfsMft as u8 {
                    if let Ok(guard) = store_ref.read() {
                        if !guard.nodes.is_empty() && !guard.vol_scope_hashes.is_empty() {
                            let old_map: HashMap<u8, u64> =
                                guard.vol_scope_hashes.iter().copied().collect();
                            let mut to_scan = Vec::new();
                            for &(v, h) in &new_vol_hashes {
                                if old_map.get(&v).copied() == Some(h) {
                                    retained_vols.insert(v);
                                } else {
                                    to_scan.push(v);
                                }
                            }
                            scan_vols_opt = Some(to_scan);
                            diff_ready = true;
                        }
                    }
                }
                if !diff_ready && !cfg_clone.index_roots.is_empty() {
                    scan_vols_opt = Some(new_vol_hashes.iter().map(|&(v, _)| v).collect());
                }
            } else if !cfg_clone.index_roots.is_empty() {
                // 手动「重建索引」也仅重扫用户实际勾选了目录的磁盘，不白扫未勾选的慢盘！
                scan_vols_opt = Some(new_vol_hashes.iter().map(|&(v, _)| v).collect());
            }

            if resumed_cursors.is_none() {
                scanning_ref.store(true, Ordering::SeqCst);
            }

            // 2. 直连只读 NTFS MFT 服务命名管道
            if let Some(pipe_handle) = try_connect_mft_pipe() {
                if gen_ref.load(Ordering::SeqCst) != my_gen {
                    unsafe {
                        let _ = CloseHandle(pipe_handle);
                    }
                    return;
                }
                pipe_slot_ref.store(pipe_handle.0 as isize, Ordering::SeqCst);
                mft_active_ref.store(true, Ordering::SeqCst);

                let ok = run_mft_pipe_session(
                    pipe_handle,
                    &cfg_clone,
                    scope_hash,
                    &new_vol_hashes,
                    &cache_path,
                    resumed_cursors.as_deref(),
                    scan_vols_opt.as_deref(),
                    &retained_vols,
                    &store_ref,
                    &scanning_ref,
                    &backend_ref,
                    &dirty_ref,
                    &event_tx_ref,
                    &gen_ref,
                    my_gen,
                );

                let _ = pipe_slot_ref.compare_exchange(
                    pipe_handle.0 as isize,
                    0,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
                unsafe {
                    let _ = CloseHandle(pipe_handle);
                }
                if gen_ref.load(Ordering::SeqCst) == my_gen {
                    mft_active_ref.store(false, Ordering::SeqCst);
                }
                if ok || gen_ref.load(Ordering::SeqCst) != my_gen {
                    if gen_ref.load(Ordering::SeqCst) == my_gen {
                        scanning_ref.store(false, Ordering::SeqCst);
                        notify_index_updated(&event_tx_ref);
                    }
                    return;
                }
            } else if resumed_cursors.is_some() {
                // 已有有效本地快照但服务暂未就绪：保留快照不丢数据
                scanning_ref.store(false, Ordering::SeqCst);
                notify_index_updated(&event_tx_ref);
                return;
            }

            if gen_ref.load(Ordering::SeqCst) != my_gen {
                return;
            }

            // 3. 服务未安装/未运行：无缝降级为免权限 WalkDir -> 写入同一套紧凑 ArenaStore
            backend_ref.store(IndexBackend::WalkDir as u8, Ordering::SeqCst);
            let built = build_store_via_walkdir(&cfg_clone);
            if gen_ref.load(Ordering::SeqCst) == my_gen {
                if let Ok(mut guard) = store_ref.write() {
                    *guard = built;
                }
                scanning_ref.store(false, Ordering::SeqCst);
                notify_index_updated(&event_tx_ref);
                trim_working_set();
            }
        });
    }

    pub fn upsert_path(&self, path: &Path) {
        if self.mft_listener_active.load(Ordering::Relaxed) {
            return;
        }
        if !path.exists() {
            self.remove_path(path);
            return;
        }
        let is_dir = path.is_dir();
        let Some(raw_name) = path.file_name().map(|s| s.to_string_lossy().to_string()) else {
            return;
        };
        if !is_dir && is_os_placeholder_file(&raw_name) {
            return;
        }
        let is_lnk = !is_dir && eq_ignore_ascii_ext(&raw_name, ".lnk");
        if is_lnk && is_junk_lnk(&raw_name) {
            return;
        }
        let display_name = if is_lnk {
            raw_name[..raw_name.len() - 4].trim().to_string()
        } else {
            raw_name.clone()
        };
        if display_name.is_empty() {
            return;
        }
        let path_str = path.to_string_lossy().to_string();
        let path_low = path_str.to_lowercase();
        let has_cjk = has_non_ascii(&display_name);
        let py_enc = if has_cjk {
            encode_pinyin(&display_name)
        } else {
            String::new()
        };
        let mut flags = 0u16;
        if is_dir {
            flags |= FLAG_DIR;
        } else if is_app_ext_fast(&raw_name) {
            flags |= FLAG_APP;
        }
        if has_cjk {
            flags |= FLAG_CJK;
        }
        if is_lnk {
            flags |= FLAG_LNK;
        }

        if let Ok(mut guard) = self.store.write() {
            if let Some(&old_idx) = guard.walk_path_to_idx.get(path_low.as_str()) {
                let n = &mut guard.nodes[old_idx as usize];
                if (n.flags() & FLAG_DELETED) == 0 {
                    n.flags_vol |= FLAG_DELETED;
                    guard.live_count = guard.live_count.saturating_sub(1);
                }
            }
            let idx = guard.push_node(
                0,
                NO_PARENT,
                0,
                &display_name,
                &py_enc,
                now_unix_mins(),
                flags,
                Some(path_str),
                None,
                false,
            );
            guard.walk_path_to_idx.insert(path_low.into_boxed_str(), idx);
        }
    }

    pub fn remove_path(&self, path: &Path) {
        if self.mft_listener_active.load(Ordering::Relaxed) {
            return;
        }
        let target_low = path.to_string_lossy().to_lowercase();
        if let Ok(mut guard) = self.store.write() {
            if let Some(idx) = guard.walk_path_to_idx.remove(target_low.as_str()) {
                let n = &mut guard.nodes[idx as usize];
                if (n.flags() & FLAG_DELETED) == 0 {
                    n.flags_vol |= FLAG_DELETED;
                    guard.live_count = guard.live_count.saturating_sub(1);
                }
            }
        }
    }

    /// 毫秒级混合检索（24B 缓存友好节点 + u64 位掩码 1ns 预筛 + 零堆分配小写缓冲 + memchr SIMD + 4 线程 Top-K）
    pub fn search(
        &self,
        query: &str,
        cfg: &AppConfig,
        recent: &RecentStore,
        folders_only: bool,
        limit: usize,
    ) -> Vec<SearchResult> {
        let q = query.trim().to_lowercase();
        let mut results: Vec<SearchResult> = Vec::with_capacity(limit + 16);
        let mut seen_targets: HashSet<String> = HashSet::new();

        if q.is_empty() {
            for (idx, sc) in cfg.shortcuts.iter().enumerate() {
                let kind = sc.resolved_kind();
                if folders_only && kind != ShortcutKind::Folder {
                    continue;
                }
                let norm = sc.target.trim().trim_end_matches('\\').to_lowercase();
                if seen_targets.insert(norm) {
                    results.push(SearchResult {
                        name: sc.name.clone(),
                        target: sc.target.clone(),
                        kind,
                        group: sc.group.clone(),
                        source: ResultSource::Shortcut,
                        score: 10000 - idx as i32,
                    });
                }
            }
            for (idx, rp) in recent.paths.iter().enumerate() {
                let p = Path::new(rp);
                let is_dir = looks_like_dir_fast(p);
                if folders_only && !is_dir {
                    continue;
                }
                let norm = rp.trim().trim_end_matches('\\').to_lowercase();
                if seen_targets.insert(norm) {
                    let name = p
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| rp.clone());
                    results.push(SearchResult {
                        name,
                        target: rp.clone(),
                        kind: if is_dir {
                            ShortcutKind::Folder
                        } else {
                            ShortcutKind::App
                        },
                        group: Some("最近".into()),
                        source: ResultSource::Recent,
                        score: 5000 - idx as i32,
                    });
                }
                if results.len() >= limit {
                    break;
                }
            }
            results.truncate(limit);
            return results;
        }

        let clean_full_chars = clean_query_to_chars(&q);
        let full_q_mask = compute_query_mask(&clean_full_chars);

        let clean_tokens: Vec<(String, Vec<char>, u64)> = q
            .split_whitespace()
            .filter_map(|raw_tk| {
                let tk_clean: String = raw_tk
                    .chars()
                    .filter(|c| {
                        c.is_ascii_alphanumeric()
                            || (!c.is_ascii() && !matches!(c, '’' | '‘' | 'ʼ' | '\u{200b}'))
                    })
                    .collect();
                if tk_clean.is_empty() {
                    None
                } else {
                    let chars = clean_query_to_chars(&tk_clean);
                    let mask = compute_query_mask(&chars);
                    Some((tk_clean, chars, mask))
                }
            })
            .collect();

        // 1. 匹配固定快捷方式（最高权重）
        for sc in &cfg.shortcuts {
            let kind = sc.resolved_kind();
            if folders_only && kind != ShortcutKind::Folder {
                continue;
            }
            let name_low = sc.name.to_lowercase();
            let path_low = sc.target.to_lowercase();
            let alias_low = sc.alias.as_deref().unwrap_or("").to_lowercase();
            let py_enc = if has_non_ascii(&sc.name) {
                encode_pinyin(&sc.name)
            } else {
                String::new()
            };

            if let Some(base_score) = score_with_path(
                &clean_full_chars,
                &clean_tokens,
                &name_low,
                &path_low,
                &py_enc,
                &alias_low,
            ) {
                let norm = path_low.trim_end_matches('\\').to_string();
                if seen_targets.insert(norm) {
                    results.push(SearchResult {
                        name: sc.name.clone(),
                        target: sc.target.clone(),
                        kind,
                        group: sc.group.clone(),
                        source: ResultSource::Shortcut,
                        score: base_score + 5000,
                    });
                }
            }
        }

        // 2. 匹配最近访问
        for rp in &recent.paths {
            let p = Path::new(rp);
            let is_dir = looks_like_dir_fast(p);
            if folders_only && !is_dir {
                continue;
            }
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| rp.clone());
            let name_low = name.to_lowercase();
            let path_low = rp.to_lowercase();
            let py_enc = if has_non_ascii(&name) {
                encode_pinyin(&name)
            } else {
                String::new()
            };
            if let Some(base_score) = score_with_path(
                &clean_full_chars,
                &clean_tokens,
                &name_low,
                &path_low,
                &py_enc,
                "",
            ) {
                let norm = path_low.trim_end_matches('\\').to_string();
                if seen_targets.insert(norm) {
                    results.push(SearchResult {
                        name,
                        target: rp.clone(),
                        kind: if is_dir {
                            ShortcutKind::Folder
                        } else {
                            ShortcutKind::App
                        },
                        group: Some("最近".into()),
                        source: ResultSource::Recent,
                        score: base_score + 2500,
                    });
                }
            }
        }

        // 3. 并行 24B 紧凑节点扫描 + u64 位掩码 1ns 预筛 + 零分配小写复用缓冲 + Top-K 剪枝
        let now_mins = now_unix_mins();
        let is_single_word = clean_tokens.len() <= 1 && !q.contains('\\');
        let single_tk_str = if clean_tokens.len() == 1 {
            Some(clean_tokens[0].0.as_str())
        } else {
            None
        };
        let single_same = clean_tokens.len() == 1
            && clean_tokens[0].1.as_slice() == clean_full_chars.as_slice();
        let single_finder = single_tk_str.map(|s| memmem::Finder::new(s.as_bytes()));

        if let Ok(store) = self.store.read() {
            let keep_k = (limit * 3).max(64);
            let mut top_indices: Vec<(i32, u32)> = store
                .nodes
                .par_iter()
                .enumerate()
                .fold(
                    || {
                        (
                            Vec::<(i32, u32)>::with_capacity(keep_k * 2),
                            i32::MIN,
                            String::with_capacity(260),
                        )
                    },
                    |(mut buf, mut floor, mut lower_scratch), (idx_usize, node)| {
                        let flags = node.flags();
                        if (flags & FLAG_DELETED) != 0 {
                            return (buf, floor, lower_scratch);
                        }
                        if folders_only && (flags & FLAG_DIR) == 0 {
                            return (buf, floor, lower_scratch);
                        }

                        // ★ 核心 1ns 硬件位图预筛（单条 24B 紧凑节点在 L1/L2 Cache 顺序流过，99% 非候选不摸字符串！）
                        if is_single_word {
                            if (node.char_mask & full_q_mask) != full_q_mask {
                                return (buf, floor, lower_scratch);
                            }
                        } else if !clean_tokens.is_empty()
                            && !clean_tokens
                                .iter()
                                .any(|(_, _, m)| (node.char_mask & *m) == *m)
                        {
                            return (buf, floor, lower_scratch);
                        }

                        let idx = idx_usize as u32;
                        let raw_name = store.name_of(node);
                        to_lower_into(raw_name, &mut lower_scratch);
                        let name_low = lower_scratch.as_str();
                        let py_enc = store.py_of(node);
                        let alias = store.alias_of(idx);

                        let base_opt = if is_single_word {
                            score_single_token_fast(
                                &clean_full_chars,
                                single_tk_str.unwrap_or(&q),
                                single_same,
                                single_finder.as_ref(),
                                name_low,
                                py_enc,
                                alias,
                            )
                        } else {
                            // 多词（如 "工控 运动控制" 或 "运动控制 工控"）：先验证至少一个词命中文件名本身，再惰性拼路径！
                            let any_name_hit = clean_tokens.iter().any(|(tk, tk_c, m)| {
                                (node.char_mask & *m) == *m
                                    && (name_low.contains(tk.as_str())
                                        || (!py_enc.is_empty()
                                            && (match_pinyin_query_chars(tk_c, name_low, py_enc)
                                                .is_some()
                                                || is_py_initial_subsequence(tk.as_str(), py_enc)))
                                        || (!alias.is_empty() && alias.contains(tk.as_str())))
                            });
                            if !any_name_hit {
                                None
                            } else {
                                let full_path_low = store.reconstruct_path(idx).to_lowercase();
                                score_with_path(
                                    &clean_full_chars,
                                    &clean_tokens,
                                    name_low,
                                    &full_path_low,
                                    py_enc,
                                    alias,
                                )
                            }
                        };

                        let Some(s) = base_opt else {
                            return (buf, floor, lower_scratch);
                        };

                        let is_sys = (flags & FLAG_SYSTEM) != 0;
                        let is_app = (flags & FLAG_APP) != 0;
                        let is_dir = (flags & FLAG_DIR) != 0;
                        let bonus = if is_sys {
                            1450
                        } else if is_app {
                            920
                        } else if is_dir {
                            650
                        } else {
                            0
                        };

                        let mtime_mins = store.mtimes.get(idx_usize).copied().unwrap_or(0);
                        let recency_bonus = if !is_sys && mtime_mins > 0 && now_mins > mtime_mins {
                            let age_hours = (now_mins - mtime_mins) / 60;
                            if age_hours < 24 {
                                120
                            } else if age_hours < 24 * 7 {
                                60
                            } else if age_hours < 24 * 30 {
                                25
                            } else {
                                0
                            }
                        } else {
                            0
                        };

                        let total = s + bonus + recency_bonus;
                        if buf.len() < keep_k || total > floor {
                            buf.push((total, idx));
                            if buf.len() >= keep_k * 2 {
                                buf.select_nth_unstable_by(keep_k, |a, b| b.0.cmp(&a.0));
                                buf.truncate(keep_k);
                                floor = buf.iter().map(|x| x.0).min().unwrap_or(i32::MIN);
                            }
                        }
                        (buf, floor, lower_scratch)
                    },
                )
                .map(|(mut buf, _, _)| {
                    if buf.len() > keep_k {
                        buf.select_nth_unstable_by(keep_k, |a, b| b.0.cmp(&a.0));
                        buf.truncate(keep_k);
                    }
                    buf
                })
                .reduce(Vec::new, |mut a, mut b| {
                    a.append(&mut b);
                    a
                });

            top_indices.sort_unstable_by(|a, b| b.0.cmp(&a.0));
            for (total_score, idx) in top_indices {
                let node = &store.nodes[idx as usize];
                let flags = node.flags();
                let full_path = store.reconstruct_path(idx);
                let norm = full_path.trim_end_matches('\\').to_lowercase();
                if seen_targets.insert(norm) {
                    let is_sys = (flags & FLAG_SYSTEM) != 0;
                    let is_app = (flags & FLAG_APP) != 0;
                    let is_dir = (flags & FLAG_DIR) != 0;
                    let depth_penalty = if is_sys {
                        0
                    } else {
                        (full_path.matches('\\').count() as i32) * 6
                    };
                    let kind = if is_sys && full_path.contains(' ') {
                        ShortcutKind::Cmd
                    } else if is_dir {
                        ShortcutKind::Folder
                    } else {
                        ShortcutKind::App
                    };
                    results.push(SearchResult {
                        name: store.name_of(node).to_string(),
                        target: full_path,
                        kind,
                        group: if is_sys { Some("系统".into()) } else { None },
                        source: if is_sys {
                            ResultSource::SystemTool
                        } else if !is_dir && !is_app {
                            ResultSource::IndexedFile
                        } else {
                            ResultSource::Indexed
                        },
                        score: total_score - depth_penalty,
                    });
                    if results.len() >= limit * 2 {
                        break;
                    }
                }
            }
        }

        results.sort_unstable_by(|a, b| b.score.cmp(&a.score));
        results.truncate(limit);
        results
    }
}

#[inline]
fn now_unix_mins() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.as_secs() / 60) as u32)
        .unwrap_or(0)
}

/// 单词极速评分（零堆分配、memchr SIMD 子串、纯 ASCII 跳过拼音引擎）
#[inline]
fn score_single_token_fast(
    clean_full_chars: &[char],
    tk: &str,
    single_same: bool,
    finder: Option<&memmem::Finder<'_>>,
    name: &str,
    py_encoded: &str,
    alias: &str,
) -> Option<i32> {
    let whole_py = if !py_encoded.is_empty() {
        match_pinyin_query_chars(clean_full_chars, name, py_encoded)
    } else {
        None
    };

    let tk_score = if !alias.is_empty() && alias.split_whitespace().any(|a| a == tk) {
        Some(2100)
    } else if !alias.is_empty() && alias.split_whitespace().any(|a| a.starts_with(tk)) {
        Some(1700)
    } else if name == tk {
        Some(1800)
    } else if name.starts_with(tk) {
        Some(1450)
    } else if let Some(py_s) = if single_same {
        whole_py
    } else if !py_encoded.is_empty() {
        let tk_c = clean_query_to_chars(tk);
        match_pinyin_query_chars(&tk_c, name, py_encoded)
    } else {
        None
    } {
        Some(py_s)
    } else if finder.map_or_else(
        || name.contains(tk),
        |f| f.find(name.as_bytes()).is_some(),
    ) {
        Some(850)
    } else if !py_encoded.is_empty() && is_py_initial_subsequence(tk, py_encoded) {
        Some(420)
    } else if py_encoded.is_empty() && tk.len() >= 2 && is_subsequence(tk, name) {
        Some(390)
    } else {
        None
    };

    let best = match (whole_py, tk_score) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }?;
    Some(best - (name.chars().count() as i32).min(60))
}

fn score_with_path(
    clean_full_chars: &[char],
    clean_tokens: &[(String, Vec<char>, u64)],
    name: &str,
    path: &str,
    py_encoded: &str,
    alias: &str,
) -> Option<i32> {
    let whole_py = if !py_encoded.is_empty() {
        match_pinyin_query_chars(clean_full_chars, name, py_encoded)
    } else {
        None
    };
    let single_same_token =
        clean_tokens.len() == 1 && clean_tokens[0].1.as_slice() == clean_full_chars;

    let mut token_total = Some(0i32);
    for (tk_str, tk_chars, _) in clean_tokens {
        let tk = tk_str.as_str();
        let s = if !alias.is_empty() && alias.split_whitespace().any(|a| a == tk) {
            2100
        } else if !alias.is_empty() && alias.split_whitespace().any(|a| a.starts_with(tk)) {
            1700
        } else if name == tk {
            1800
        } else if name.starts_with(tk) {
            1450
        } else if let Some(py_s) = if single_same_token {
            whole_py
        } else if !py_encoded.is_empty() {
            match_pinyin_query_chars(tk_chars, name, py_encoded)
        } else {
            None
        } {
            py_s
        } else if name.contains(tk) {
            850
        } else if path.contains(tk) {
            320
        } else if !py_encoded.is_empty() && is_py_initial_subsequence(tk, py_encoded) {
            420
        } else if py_encoded.is_empty() && tk.len() >= 2 && is_subsequence(tk, name) {
            390
        } else {
            token_total = None;
            break;
        };
        if let Some(ref mut acc) = token_total {
            *acc += s;
        }
    }

    let best = match (whole_py, token_total) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }?;

    Some(best - (name.chars().count() as i32).min(60))
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    if needle.len() < 2 {
        return false;
    }
    let mut h_iter = haystack.chars();
    for nc in needle.chars() {
        if !h_iter.any(|hc| hc == nc) {
            return false;
        }
    }
    true
}

fn looks_like_dir_fast(p: &Path) -> bool {
    let Some(ext) = p.extension().and_then(|e| e.to_str()) else {
        return true;
    };
    !matches!(
        ext.to_ascii_lowercase().as_str(),
        "exe"
            | "lnk"
            | "bat"
            | "cmd"
            | "msi"
            | "txt"
            | "md"
            | "pdf"
            | "doc"
            | "docx"
            | "xls"
            | "xlsx"
            | "ppt"
            | "pptx"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "svg"
            | "webp"
            | "bmp"
            | "ico"
            | "heic"
            | "tif"
            | "tiff"
            | "mp4"
            | "mkv"
            | "avi"
            | "mov"
            | "mp3"
            | "wav"
            | "flac"
            | "zip"
            | "rar"
            | "7z"
            | "dxf"
            | "dwg"
            | "dpa"
            | "isp"
            | "dvp"
            | "elcx"
            | "diade"
            | "prog"
            | "mcp"
            | "py"
            | "rs"
            | "js"
            | "ts"
            | "json"
            | "toml"
            | "yaml"
            | "yml"
            | "xml"
            | "ini"
            | "cfg"
            | "dll"
            | "sln"
            | "csproj"
            | "c"
            | "h"
            | "cpp"
            | "go"
            | "java"
            | "ps1"
            | "sh"
            | "html"
            | "css"
            | "csv"
            | "log"
    )
}

// ============================================================================
// NTFS MFT + USN 命名管道客户端（Everything 级单遍冷扫 + 断点续传 + 自定义范围全量保留）
// ============================================================================

struct RawMftRec {
    rec_num: u64,
    parent_num: u64,
    mtime_mins: u32,
    name_off: u32,
    name_len: u16,
    vol: u8,
    is_dir: bool,
}

fn try_connect_mft_pipe() -> Option<HANDLE> {
    let wide = to_wide(MFT_PIPE_NAME);
    for attempt in 0..6 {
        unsafe {
            match CreateFileW(
                PCWSTR(wide.as_ptr()),
                (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                Default::default(),
                None,
            ) {
                Ok(h) if h != INVALID_HANDLE_VALUE => return Some(h),
                _ => {
                    if GetLastError() == ERROR_PIPE_BUSY && attempt < 5 {
                        std::thread::sleep(Duration::from_millis(25));
                        continue;
                    }
                    return None;
                }
            }
        }
    }
    None
}

fn pipe_write_all(handle: HANDLE, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        let mut written = 0u32;
        let ok = unsafe { WriteFile(handle, Some(data), Some(&mut written), None).is_ok() };
        if !ok || written == 0 {
            return false;
        }
        data = &data[written as usize..];
    }
    true
}

fn pipe_read_exact(handle: HANDLE, mut buf: &mut [u8]) -> bool {
    while !buf.is_empty() {
        let mut n = 0u32;
        let ok = unsafe { ReadFile(handle, Some(buf), Some(&mut n), None).is_ok() };
        if !ok || n == 0 {
            return false;
        }
        buf = &mut buf[n as usize..];
    }
    true
}

fn read_frame(handle: HANDLE, payload: &mut Vec<u8>) -> Option<u8> {
    let mut hdr = [0u8; 5];
    if !pipe_read_exact(handle, &mut hdr) {
        return None;
    }
    let msg_type = hdr[0];
    let len = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    if len > 64 * 1024 * 1024 {
        return None;
    }
    payload.resize(len, 0);
    if len > 0 && !pipe_read_exact(handle, payload) {
        return None;
    }
    Some(msg_type)
}

fn parse_vol_cursors(payload: &[u8]) -> Vec<VolUsnCursor> {
    if payload.is_empty() {
        return Vec::new();
    }
    let cnt = payload[0] as usize;
    let mut out = Vec::with_capacity(cnt);
    for i in 0..cnt {
        let off = 1 + i * 17;
        if off + 17 > payload.len() {
            break;
        }
        let vol = payload[off];
        let jid = u64::from_le_bytes(payload[off + 1..off + 9].try_into().unwrap());
        let usn = i64::from_le_bytes(payload[off + 9..off + 17].try_into().unwrap());
        out.push(VolUsnCursor {
            vol,
            journal_id: jid,
            next_usn: usn,
        });
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn run_mft_pipe_session(
    handle: HANDLE,
    cfg: &AppConfig,
    scope_hash: u64,
    new_vol_hashes: &[(u8, u64)],
    cache_path: &Path,
    resumed_cursors: Option<&[VolUsnCursor]>,
    scan_vols_opt: Option<&[u8]>,
    retained_vols: &HashSet<u8>,
    store_ref: &Arc<RwLock<ArenaStore>>,
    scanning_ref: &Arc<AtomicBool>,
    backend_ref: &Arc<AtomicU8>,
    dirty_ref: &Arc<AtomicBool>,
    event_tx_ref: &Arc<RwLock<Option<flume::Sender<crate::win32_bridge::AppEvent>>>>,
    gen_ref: &Arc<AtomicU64>,
    my_gen: u64,
) -> bool {
    let excludes: HashSet<String> = build_mft_exclude_set(cfg);
    let mut frame_buf: Vec<u8> = Vec::with_capacity(512 * 1024);
    let mut need_full_snapshot = true;
    let mut allow_empty_recs = false;

    // 1. 若命中本地 `index.qjc`，先发 `CMD_RESUME_USN (0x02)` 请求几毫秒增量续传！
    if let Some(cursors) = resumed_cursors {
        let mut req = Vec::with_capacity(2 + cursors.len() * 17);
        req.push(CMD_RESUME_USN);
        req.push(cursors.len().min(26) as u8);
        for c in cursors.iter().take(26) {
            req.push(c.vol);
            req.extend_from_slice(&c.journal_id.to_le_bytes());
            req.extend_from_slice(&c.next_usn.to_le_bytes());
        }
        if !pipe_write_all(handle, &req) {
            return false;
        }

        let mut delta_applied = false;
        while let Some(msg_type) = read_frame(handle, &mut frame_buf) {
            if gen_ref.load(Ordering::SeqCst) != my_gen {
                return true;
            }
            match msg_type {
                MSG_USN_UPSERT => {
                    if apply_usn_upserts(&frame_buf, store_ref, &excludes) {
                        delta_applied = true;
                    }
                }
                MSG_USN_DELETE => {
                    if apply_usn_deletes(&frame_buf, store_ref) {
                        delta_applied = true;
                    }
                }
                MSG_VOL_CURSORS => {
                    let next_cursors = parse_vol_cursors(&frame_buf);
                    if !next_cursors.is_empty() {
                        if let Ok(mut guard) = store_ref.write() {
                            guard.vol_cursors = next_cursors;
                        }
                    }
                }
                MSG_RESUME_OK => {
                    need_full_snapshot = false;
                    if delta_applied {
                        notify_index_updated(event_tx_ref);
                        if let Ok(guard) = store_ref.read() {
                            let _ = guard.save_to_file(cache_path);
                        }
                    }
                    break;
                }
                MSG_RESUME_NEED_FULL => {
                    need_full_snapshot = true;
                    scanning_ref.store(true, Ordering::SeqCst);
                    break;
                }
                _ => {}
            }
        }
    } else if let Some(scan_vols) = scan_vols_opt {
        // 按卷定向扫描（0x03）：仅让服务扫描范围变动的目标卷，未改动慢盘（如 D:）0 磁盘 I/O！
        allow_empty_recs = scan_vols.is_empty();
        let cnt = scan_vols.len().min(26);
        let mut req = Vec::with_capacity(2 + cnt);
        req.push(CMD_SCAN_VOLUMES);
        req.push(cnt as u8);
        req.extend_from_slice(&scan_vols[..cnt]);
        if !pipe_write_all(handle, &req) {
            return false;
        }
    } else {
        // 无本地缓存或全盘重扫：直接发 `CMD_FULL_SNAPSHOT (0x01)`
        if !pipe_write_all(handle, &[CMD_FULL_SNAPSHOT]) {
            return false;
        }
    }

    // 2. 冷扫/单卷定向扫描流式接收 `$MFT` 数据，与内存中未改动卷零 I/O 合并打包为 24B `ArenaStore`
    if need_full_snapshot {
        let mut raw_recs: Vec<RawMftRec> = Vec::with_capacity(if allow_empty_recs { 0 } else { 300_000 });
        let mut raw_names: Vec<u8> = Vec::with_capacity(if allow_empty_recs { 0 } else { 10 * 1024 * 1024 });
        let mut snapshot_cursors: Vec<VolUsnCursor> = Vec::new();
        let mut got_snapshot_end = false;

        while let Some(msg_type) = read_frame(handle, &mut frame_buf) {
            if gen_ref.load(Ordering::SeqCst) != my_gen {
                return true;
            }
            match msg_type {
                MSG_VOL_CURSORS => {
                    snapshot_cursors = parse_vol_cursors(&frame_buf);
                }
                MSG_SNAPSHOT_BATCH => {
                    parse_packed_records(&frame_buf, &mut raw_recs, &mut raw_names);
                }
                MSG_SNAPSHOT_END => {
                    got_snapshot_end = true;
                    break;
                }
                _ => {}
            }
        }

        if !got_snapshot_end || (raw_recs.is_empty() && !allow_empty_recs) {
            return false;
        }

        let built_store = if !retained_vols.is_empty() {
            if let Ok(old_guard) = store_ref.read() {
                build_arena_from_mft_with_retained(
                    &raw_recs,
                    &raw_names,
                    cfg,
                    &excludes,
                    snapshot_cursors,
                    scope_hash,
                    new_vol_hashes,
                    Some((&*old_guard, retained_vols)),
                )
            } else {
                build_arena_from_mft_with_retained(
                    &raw_recs,
                    &raw_names,
                    cfg,
                    &excludes,
                    snapshot_cursors,
                    scope_hash,
                    new_vol_hashes,
                    None,
                )
            }
        } else {
            build_arena_from_mft_with_retained(
                &raw_recs,
                &raw_names,
                cfg,
                &excludes,
                snapshot_cursors,
                scope_hash,
                new_vol_hashes,
                None,
            )
        };
        drop(raw_recs);
        drop(raw_names);
        frame_buf.clear();
        frame_buf.shrink_to(512 * 1024);

        if gen_ref.load(Ordering::SeqCst) != my_gen {
            return true;
        }

        if let Ok(mut guard) = store_ref.write() {
            *guard = built_store;
        }
        dirty_ref.store(false, Ordering::SeqCst);
        backend_ref.store(IndexBackend::NtfsMft as u8, Ordering::SeqCst);
        scanning_ref.store(false, Ordering::SeqCst);
        notify_index_updated(event_tx_ref);

        if let Ok(guard) = store_ref.read() {
            let _ = guard.save_to_file(cache_path);
        }

        // 立刻将临时扫描缓冲归还操作系统，保持常驻内存极致精简！
        trim_working_set();
    }

    // 3. 持续接收实时 USN 增量帧，毫秒级热更新并周期性静默刷盘 `index.qjc`
    let mut dirty_ops: usize = 0;
    let mut last_flush = Instant::now();

    while let Some(msg_type) = read_frame(handle, &mut frame_buf) {
        if gen_ref.load(Ordering::SeqCst) != my_gen {
            return true;
        }
        match msg_type {
            MSG_USN_UPSERT => {
                if apply_usn_upserts(&frame_buf, store_ref, &excludes) {
                    dirty_ops += 1;
                    dirty_ref.store(true, Ordering::Relaxed);
                }
            }
            MSG_USN_DELETE => {
                if apply_usn_deletes(&frame_buf, store_ref) {
                    dirty_ops += 1;
                    dirty_ref.store(true, Ordering::Relaxed);
                }
            }
            MSG_VOL_CURSORS => {
                let next_cursors = parse_vol_cursors(&frame_buf);
                if !next_cursors.is_empty() {
                    if let Ok(mut guard) = store_ref.write() {
                        guard.vol_cursors = next_cursors;
                    }
                }
            }
            MSG_HEARTBEAT => {
                // 护盘策略：仅在真正累积 >=2000 条新建/删除/改名，或每 30 分钟刷盘一次（正常退出时亦会补刷），绝不每分钟白写 SSD！
                if dirty_ops > 0
                    && (dirty_ops >= 2000 || last_flush.elapsed() >= Duration::from_secs(1800))
                {
                    if let Ok(guard) = store_ref.read() {
                        if guard.save_to_file(cache_path).is_ok() {
                            dirty_ops = 0;
                            dirty_ref.store(false, Ordering::Relaxed);
                            last_flush = Instant::now();
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // 管道断开前若尚有未落盘增量，补刷一次
    if dirty_ops > 0 {
        if let Ok(guard) = store_ref.read() {
            if guard.save_to_file(cache_path).is_ok() {
                dirty_ref.store(false, Ordering::Relaxed);
            }
        }
    }

    true
}

fn parse_packed_records(data: &[u8], out_recs: &mut Vec<RawMftRec>, out_names: &mut Vec<u8>) {
    let mut off = 0usize;
    while off + 24 <= data.len() {
        let vol = data[off];
        let is_dir = data[off + 1] != 0;
        let name_len = u16::from_le_bytes([data[off + 2], data[off + 3]]) as usize;
        let mtime_mins =
            u32::from_le_bytes([data[off + 4], data[off + 5], data[off + 6], data[off + 7]]);
        let rec_num = u64::from_le_bytes([
            data[off + 8],
            data[off + 9],
            data[off + 10],
            data[off + 11],
            data[off + 12],
            data[off + 13],
            data[off + 14],
            data[off + 15],
        ]);
        let parent_num = u64::from_le_bytes([
            data[off + 16],
            data[off + 17],
            data[off + 18],
            data[off + 19],
            data[off + 20],
            data[off + 21],
            data[off + 22],
            data[off + 23],
        ]);
        off += 24;
        if off + name_len > data.len() {
            break;
        }
        let name_bytes = &data[off..off + name_len];
        off += name_len;
        if name_len == 0 || std::str::from_utf8(name_bytes).is_err() {
            continue;
        }
        let name_off = out_names.len() as u32;
        out_names.extend_from_slice(name_bytes);
        out_recs.push(RawMftRec {
            rec_num,
            parent_num,
            mtime_mins,
            name_off,
            name_len: name_len as u16,
            vol,
            is_dir,
        });
    }
}

fn build_mft_exclude_set(cfg: &AppConfig) -> HashSet<String> {
    let mut set: HashSet<String> = cfg
        .exclude_dirs
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    // 补充绝对无价值的 Windows 内核碎片/回收站目录
    for extra in [
        "$recycle.bin",
        "system volume information",
        "winsxs",
        "config.msi",
        "msocache",
        "onedrivetemp",
        "crashdumps",
        "shadercache",
        "d3dscache",
    ] {
        set.insert(extra.to_string());
    }
    set
}

/// 解析用户自定义的 `cfg.index_roots` 为 `(vol_upper, 小写路径段列表, 规范原路径)`
struct ParsedRoot {
    vol: u8,
    segments: Vec<String>,
    display_path: String,
}

fn parse_index_roots(roots: &[String]) -> Vec<ParsedRoot> {
    let mut out = Vec::new();
    for raw in roots {
        let cleaned = raw.trim().replace('/', "\\");
        let bytes = cleaned.as_bytes();
        if bytes.len() < 2 || bytes[1] != b':' || !bytes[0].is_ascii_alphabetic() {
            continue;
        }
        let vol = bytes[0].to_ascii_uppercase();
        let rest = cleaned[2..].trim_matches('\\');
        if rest.is_empty() {
            out.push(ParsedRoot {
                vol,
                segments: Vec::new(),
                display_path: format!("{}:\\", vol as char),
            });
        } else {
            let segs: Vec<String> = rest
                .split('\\')
                .filter(|s| !s.is_empty())
                .map(|s| s.to_lowercase())
                .collect();
            let display_path = format!("{}:\\{}", vol as char, rest);
            out.push(ParsedRoot {
                vol,
                segments: segs,
                display_path,
            });
        }
    }
    out
}

/// 在全盘原始 MFT 目录树中精准解析用户自定义 `index_roots` 对应的 FRN 集合与锚点路径
fn resolve_allowed_root_frns(
    raw_recs: &[RawMftRec],
    raw_names: &[u8],
    roots: &[String],
) -> (HashSet<u64>, HashMap<u64, String>) {
    let parsed = parse_index_roots(roots);
    let mut allowed_keys: HashSet<u64> = HashSet::new();
    let mut root_anchor_paths: HashMap<u64, String> = HashMap::new();

    if parsed.is_empty() {
        // 用户清空全部目录时，默认兜底放行所有扫到的 NTFS 卷根
        let mut seen_vols: HashSet<u8> = HashSet::new();
        for r in raw_recs {
            if seen_vols.insert(r.vol) {
                allowed_keys.insert(make_frn_key(r.vol, ROOT_RECORD));
            }
        }
        return (allowed_keys, root_anchor_paths);
    }

    // 1. 收集所有需要按段查找的目录名（通常仅十几个词！）
    let mut needed_names: HashSet<String> = HashSet::new();
    for pr in &parsed {
        if pr.segments.is_empty() {
            allowed_keys.insert(make_frn_key(pr.vol, ROOT_RECORD));
        } else {
            for seg in &pr.segments {
                needed_names.insert(seg.clone());
            }
        }
    }

    if needed_names.is_empty() {
        return (allowed_keys, root_anchor_paths);
    }

    // 2. 单遍过滤扫描：仅记录名字属于 `needed_names` 的目录 `(vol, parent_rec, lower_name) -> rec_num`
    let mut seg_lookup: HashMap<(u8, u64, String), u64> = HashMap::with_capacity(256);
    let mut lower_buf = String::with_capacity(64);
    for r in raw_recs {
        if !r.is_dir {
            continue;
        }
        let name = unsafe {
            std::str::from_utf8_unchecked(
                &raw_names[r.name_off as usize..r.name_off as usize + r.name_len as usize],
            )
        };
        to_lower_into(name, &mut lower_buf);
        if needed_names.contains(lower_buf.as_str()) {
            seg_lookup.insert((r.vol, r.parent_num, lower_buf.clone()), r.rec_num);
        }
    }

    // 3. 逐段向下解析每个自定义子目录的精确 FRN
    for pr in &parsed {
        if pr.segments.is_empty() {
            continue;
        }
        let mut cur = ROOT_RECORD;
        let mut ok = true;
        for seg in &pr.segments {
            if let Some(&child_rec) = seg_lookup.get(&(pr.vol, cur, seg.clone())) {
                cur = child_rec;
            } else {
                ok = false;
                break;
            }
        }
        if ok {
            let key = make_frn_key(pr.vol, cur);
            allowed_keys.insert(key);
            // 仅当该卷整盘未被直接加入时，记录此自定义子目录作为路径拼装锚点
            if !allowed_keys.contains(&make_frn_key(pr.vol, ROOT_RECORD)) {
                root_anchor_paths.insert(key, pr.display_path.clone());
            }
        }
    }

    // 若整盘与子目录同时配置（例如同时加了 `D:\` 和 `D:\OneDrive`），清理被整盘覆盖的冗余锚点
    root_anchor_paths.retain(|&key, _| {
        let vol = (key >> 48) as u8;
        !allowed_keys.contains(&make_frn_key(vol, ROOT_RECORD))
    });

    (allowed_keys, root_anchor_paths)
}

#[cfg(test)]
fn build_arena_from_mft(
    raw_recs: &[RawMftRec],
    raw_names: &[u8],
    cfg: &AppConfig,
    excludes: &HashSet<String>,
    vol_cursors: Vec<VolUsnCursor>,
    scope_hash: u64,
) -> ArenaStore {
    let vol_hashes = compute_vol_scope_hashes(cfg);
    build_arena_from_mft_with_retained(
        raw_recs,
        raw_names,
        cfg,
        excludes,
        vol_cursors,
        scope_hash,
        &vol_hashes,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_arena_from_mft_with_retained(
    raw_recs: &[RawMftRec],
    raw_names: &[u8],
    cfg: &AppConfig,
    excludes: &HashSet<String>,
    vol_cursors: Vec<VolUsnCursor>,
    scope_hash: u64,
    vol_scope_hashes: &[(u8, u64)],
    retained: Option<(&ArenaStore, &HashSet<u8>)>,
) -> ArenaStore {
    let n = raw_recs.len();

    // 1. 解析用户自定义索引范围 FRN + 建立目录 FRN 查表
    let (allowed_root_keys, root_anchor_paths) =
        resolve_allowed_root_frns(raw_recs, raw_names, &cfg.index_roots);

    let mut dir_key_to_raw: HashMap<u64, usize> = HashMap::with_capacity(n / 6);
    for (i, r) in raw_recs.iter().enumerate() {
        if r.is_dir {
            dir_key_to_raw.insert(make_frn_key(r.vol, r.rec_num), i);
        }
    }

    // 2. 一次线性记忆化树作用域裁剪（0 深度上限！用户范围内全部真实文件 100% 保留！）
    // state: 0=未定, 1=保留, 2=排除/范围外/孤立
    let mut state = vec![0u8; n];
    let mut path_stack: Vec<usize> = Vec::with_capacity(64);
    let mut excluded_dir_keys: HashSet<u64> = HashSet::new();
    let mut lower_buf = String::with_capacity(128);

    for i in 0..n {
        if state[i] != 0 {
            continue;
        }
        path_stack.clear();
        let mut cur = i;
        let final_state = loop {
            if state[cur] != 0 {
                break state[cur];
            }
            let r = &raw_recs[cur];
            let my_key = make_frn_key(r.vol, r.rec_num);

            // 若当前目录本身正是用户显式加入的索引根目录（哪怕上层在 ProgramData/AppData 中），立刻无条件放行！
            if r.is_dir && allowed_root_keys.contains(&my_key) {
                state[cur] = 1;
                break 1;
            }

            let name = unsafe {
                std::str::from_utf8_unchecked(
                    &raw_names[r.name_off as usize..r.name_off as usize + r.name_len as usize],
                )
            };

            if r.is_dir {
                to_lower_into(name, &mut lower_buf);
                if excludes.contains(lower_buf.as_str())
                    || (lower_buf.starts_with('.') && lower_buf != ".gemini")
                    || lower_buf.starts_with('$')
                {
                    excluded_dir_keys.insert(my_key);
                    state[cur] = 2;
                    break 2;
                }
            } else if is_os_placeholder_file(name)
                || (eq_ignore_ascii_ext(name, ".lnk") && is_junk_lnk(name))
            {
                state[cur] = 2;
                break 2;
            }

            if r.parent_num == ROOT_RECORD {
                let vol_root_key = make_frn_key(r.vol, ROOT_RECORD);
                let st = if allowed_root_keys.contains(&vol_root_key) {
                    1
                } else {
                    2
                };
                state[cur] = st;
                break st;
            }

            let pkey = make_frn_key(r.vol, r.parent_num);
            if allowed_root_keys.contains(&pkey) {
                state[cur] = 1;
                break 1;
            }
            if let Some(&p_idx) = dir_key_to_raw.get(&pkey) {
                if p_idx == cur || path_stack.len() >= 64 || path_stack.contains(&p_idx) {
                    break 2;
                }
                path_stack.push(cur);
                cur = p_idx;
            } else {
                break 2;
            }
        };

        state[cur] = final_state;
        for &node_i in &path_stack {
            state[node_i] = final_state;
            if final_state == 2 && raw_recs[node_i].is_dir {
                excluded_dir_keys
                    .insert(make_frn_key(raw_recs[node_i].vol, raw_recs[node_i].rec_num));
            }
        }
    }
    drop(dir_key_to_raw);

    // 3. 仅收集存活下标 `kept_indices`（4B/项）+ 仅对约 8% 含中文项并行算拼音（彻底消灭 PrepItem 250MB 堆碎片尖峰！）
    let kept_indices: Vec<u32> = (0..n)
        .filter_map(|i| if state[i] == 1 { Some(i as u32) } else { None })
        .collect();
    drop(state);

    let cjk_py: Vec<(u32, String)> = kept_indices
        .par_iter()
        .filter_map(|&ri| {
            let r = &raw_recs[ri as usize];
            let raw_name = unsafe {
                std::str::from_utf8_unchecked(
                    &raw_names[r.name_off as usize..r.name_off as usize + r.name_len as usize],
                )
            };
            let is_lnk = !r.is_dir && eq_ignore_ascii_ext(raw_name, ".lnk");
            let disp = if is_lnk {
                raw_name[..raw_name.len() - 4].trim()
            } else {
                raw_name
            };
            if !disp.is_empty() && has_non_ascii(disp) {
                Some((ri, encode_pinyin(disp)))
            } else {
                None
            }
        })
        .collect();

    // 4. 零堆分配单遍直装入 24B ArenaStore
    let retained_est = retained
        .map(|(old, vols)| {
            if vols.is_empty() {
                0
            } else {
                old.live_count
            }
        })
        .unwrap_or(0);
    let kept_cnt = kept_indices.len();
    let mut store = ArenaStore::new_empty();
    store.nodes.reserve(kept_cnt + retained_est + 512);
    store.mtimes.reserve(kept_cnt + retained_est + 512);
    store.name_arena.reserve((kept_cnt + retained_est) * 20);
    store.py_arena.reserve(cjk_py.len() * 24 + retained_est * 4);
    store.dir_frn_to_idx.reserve((kept_cnt + retained_est) / 6 + 64);
    store.allowed_root_keys = allowed_root_keys;
    store.excluded_dir_keys = excluded_dir_keys;
    store.vol_cursors = vol_cursors;
    store.scope_hash = scope_hash;
    store.vol_scope_hashes = vol_scope_hashes.to_vec();

    let mut seen_apps = HashSet::with_capacity(512);
    store.append_builtin_and_extra_apps(&mut seen_apps);

    // 按卷收集普通文件 (rec_num, node_idx)，最后排序压入 8B/项的紧凑 `vol_file_frns`
    let mut per_vol_files: HashMap<u8, Vec<(u32, u32)>> = HashMap::new();
    let mut placed_raw_indices: Vec<u32> = Vec::with_capacity(kept_cnt);
    let first_mft_idx = store.nodes.len();
    let mut py_cursor = 0usize;

    for &ri in &kept_indices {
        let r = &raw_recs[ri as usize];
        let raw_name = unsafe {
            std::str::from_utf8_unchecked(
                &raw_names[r.name_off as usize..r.name_off as usize + r.name_len as usize],
            )
        };
        let is_lnk = !r.is_dir && eq_ignore_ascii_ext(raw_name, ".lnk");
        let disp = if is_lnk {
            raw_name[..raw_name.len() - 4].trim()
        } else {
            raw_name
        };
        if disp.is_empty() {
            if py_cursor < cjk_py.len() && cjk_py[py_cursor].0 == ri {
                py_cursor += 1;
            }
            continue;
        }

        let py_str: &str = if py_cursor < cjk_py.len() && cjk_py[py_cursor].0 == ri {
            let s = cjk_py[py_cursor].1.as_str();
            py_cursor += 1;
            s
        } else {
            ""
        };

        let mut flags = 0u16;
        if r.is_dir {
            flags |= FLAG_DIR;
        } else if is_app_ext_fast(raw_name) {
            flags |= FLAG_APP;
        }
        if !py_str.is_empty() || has_non_ascii(disp) {
            flags |= FLAG_CJK;
        }
        if is_lnk {
            flags |= FLAG_LNK;
        }

        let key = make_frn_key(r.vol, r.rec_num);
        let anchor_fp = if r.is_dir {
            root_anchor_paths.get(&key).cloned()
        } else {
            None
        };

        let node_idx = store.push_node(
            key,
            NO_PARENT,
            r.vol,
            disp,
            py_str,
            r.mtime_mins,
            flags,
            anchor_fp,
            None,
            false,
        );
        placed_raw_indices.push(ri);

        if !r.is_dir {
            if r.rec_num <= u32::MAX as u64 {
                per_vol_files
                    .entry(r.vol)
                    .or_default()
                    .push((r.rec_num as u32, node_idx));
            } else {
                store.live_file_frn_map.insert(key, node_idx);
            }
        }
    }
    drop(cjk_py);
    drop(kept_indices);

    // 5. 第二遍 O(N) 回填 `parent_idx`（遇到锚点根目录则保持 `NO_PARENT`）
    for (offset, &ri) in placed_raw_indices.iter().enumerate() {
        let r = &raw_recs[ri as usize];
        let node_idx = (first_mft_idx + offset) as u32;
        if store.full_paths.contains_key(&node_idx) {
            continue;
        }
        if r.parent_num != ROOT_RECORD {
            let pkey = make_frn_key(r.vol, r.parent_num);
            if let Some(&pidx) = store.dir_frn_to_idx.get(&pkey) {
                store.nodes[first_mft_idx + offset].parent_idx = pidx;
            }
        }
    }
    drop(placed_raw_indices);

    // 5.5 合并未改动卷的内存索引节点（0 磁盘 I/O，同时自动压实已删除空洞并重排 parent_idx / FRN 映射）
    if let Some((old, retained_vols)) = retained {
        if !retained_vols.is_empty() && !old.nodes.is_empty() {
            let mut old_to_new = vec![NO_PARENT; old.nodes.len()];
            for (old_idx, n) in old.nodes.iter().enumerate() {
                if (n.flags() & FLAG_DELETED) != 0 {
                    continue;
                }
                let v = n.vol_letter();
                if v == 0 || !retained_vols.contains(&v) {
                    continue;
                }
                let name = old.name_of(n);
                let name_off = store.name_arena.len() as u32;
                let nb = name.as_bytes();
                let nl = nb.len().min(u16::MAX as usize);
                store.name_arena.extend_from_slice(&nb[..nl]);

                let py_off = store.append_py(old.py_of(n));
                let new_idx = store.nodes.len() as u32;
                store.nodes.push(ArenaNode {
                    char_mask: n.char_mask,
                    parent_idx: NO_PARENT,
                    name_off,
                    py_off,
                    name_len: nl as u16,
                    flags_vol: n.flags_vol,
                });
                store
                    .mtimes
                    .push(old.mtimes.get(old_idx).copied().unwrap_or(0));
                store.live_count += 1;
                old_to_new[old_idx] = new_idx;

                if let Some(fp) = old.full_paths.get(&(old_idx as u32)) {
                    store.full_paths.insert(new_idx, fp.clone());
                }
                if let Some(al) = old.aliases.get(&(old_idx as u32)) {
                    store.aliases.insert(new_idx, al.clone());
                }
            }

            // 重映射 retained 节点的 parent_idx
            for (old_idx, &new_idx) in old_to_new.iter().enumerate() {
                if new_idx == NO_PARENT {
                    continue;
                }
                let old_parent = old.nodes[old_idx].parent_idx;
                if old_parent != NO_PARENT && (old_parent as usize) < old_to_new.len() {
                    store.nodes[new_idx as usize].parent_idx = old_to_new[old_parent as usize];
                }
            }

            // 重映射目录 FRN、文件 FRN、允许根与排除目录集合
            for (&k, &old_idx) in &old.dir_frn_to_idx {
                let v = (k >> 48) as u8;
                if retained_vols.contains(&v) && (old_idx as usize) < old_to_new.len() {
                    let new_idx = old_to_new[old_idx as usize];
                    if new_idx != NO_PARENT {
                        store.dir_frn_to_idx.insert(k, new_idx);
                    }
                }
            }
            for vf in &old.vol_file_frns {
                if !retained_vols.contains(&vf.vol) {
                    continue;
                }
                let entry = per_vol_files.entry(vf.vol).or_default();
                entry.reserve(vf.rec_nums.len());
                for (&rec, &old_idx) in vf.rec_nums.iter().zip(vf.node_idxs.iter()) {
                    if (old_idx as usize) < old_to_new.len() {
                        let new_idx = old_to_new[old_idx as usize];
                        if new_idx != NO_PARENT {
                            entry.push((rec, new_idx));
                        }
                    }
                }
            }
            for (&k, &old_idx) in &old.live_file_frn_map {
                let v = (k >> 48) as u8;
                if retained_vols.contains(&v) && (old_idx as usize) < old_to_new.len() {
                    let new_idx = old_to_new[old_idx as usize];
                    if new_idx != NO_PARENT {
                        let rec = k & RECORD_NUM_MASK;
                        if rec <= u32::MAX as u64 {
                            per_vol_files
                                .entry(v)
                                .or_default()
                                .push((rec as u32, new_idx));
                        } else {
                            store.live_file_frn_map.insert(k, new_idx);
                        }
                    }
                }
            }
            for &k in &old.allowed_root_keys {
                if retained_vols.contains(&((k >> 48) as u8)) {
                    store.allowed_root_keys.insert(k);
                }
            }
            for &k in &old.excluded_dir_keys {
                if retained_vols.contains(&((k >> 48) as u8)) {
                    store.excluded_dir_keys.insert(k);
                }
            }
        }
    }

    // 6. 对每卷普通文件按 `rec_num` 排序去重并拆分为紧凑双列 `Vec<u32>`（8B/文件）
    let mut vols_sorted: Vec<(u8, Vec<(u32, u32)>)> = per_vol_files.into_iter().collect();
    vols_sorted.sort_by_key(|(v, _)| *v);
    for (vol, mut pairs) in vols_sorted {
        pairs.sort_unstable_by_key(|&(rec, _)| rec);
        pairs.dedup_by_key(|p| p.0);
        let mut rec_nums = Vec::with_capacity(pairs.len());
        let mut node_idxs = Vec::with_capacity(pairs.len());
        for (rec, nidx) in pairs {
            rec_nums.push(rec);
            node_idxs.push(nidx);
        }
        store.vol_file_frns.push(VolFileFrns {
            vol,
            rec_nums,
            node_idxs,
        });
    }

    store.shrink_to_fit();
    store
}

fn apply_usn_upserts(
    data: &[u8],
    store_ref: &Arc<RwLock<ArenaStore>>,
    excludes: &HashSet<String>,
) -> bool {
    let mut recs = Vec::new();
    let mut names = Vec::new();
    parse_packed_records(data, &mut recs, &mut names);
    if recs.is_empty() {
        return false;
    }

    let mut changed = false;
    let mut lower_buf = String::with_capacity(128);
    if let Ok(mut store) = store_ref.write() {
        for r in recs {
            let raw_name = unsafe {
                std::str::from_utf8_unchecked(
                    &names[r.name_off as usize..r.name_off as usize + r.name_len as usize],
                )
            };
            let key = make_frn_key(r.vol, r.rec_num);

            if r.is_dir {
                to_lower_into(raw_name, &mut lower_buf);
                if !store.allowed_root_keys.contains(&key)
                    && (excludes.contains(lower_buf.as_str())
                        || (lower_buf.starts_with('.') && lower_buf != ".gemini")
                        || lower_buf.starts_with('$'))
                {
                    store.excluded_dir_keys.insert(key);
                    continue;
                }
            } else if is_os_placeholder_file(raw_name)
                || (eq_ignore_ascii_ext(raw_name, ".lnk") && is_junk_lnk(raw_name))
            {
                continue;
            }

            let parent_idx = if r.parent_num == ROOT_RECORD {
                if !store
                    .allowed_root_keys
                    .contains(&make_frn_key(r.vol, ROOT_RECORD))
                {
                    continue;
                }
                NO_PARENT
            } else {
                let pkey = make_frn_key(r.vol, r.parent_num);
                if store.excluded_dir_keys.contains(&pkey) {
                    if r.is_dir {
                        store.excluded_dir_keys.insert(key);
                    }
                    continue;
                }
                match store.dir_frn_to_idx.get(&pkey).copied() {
                    Some(pidx) => pidx,
                    None => continue, // 父目录不在用户索引范围或处于排除子树内
                }
            };

            let is_lnk = !r.is_dir && eq_ignore_ascii_ext(raw_name, ".lnk");
            let disp = if is_lnk {
                raw_name[..raw_name.len() - 4].trim()
            } else {
                raw_name
            };
            if disp.is_empty() {
                continue;
            }
            let has_cjk = has_non_ascii(disp);
            let py_enc = if has_cjk {
                encode_pinyin(disp)
            } else {
                String::new()
            };
            let mut flags = 0u16;
            if r.is_dir {
                flags |= FLAG_DIR;
            } else if is_app_ext_fast(raw_name) {
                flags |= FLAG_APP;
            }
            if has_cjk {
                flags |= FLAG_CJK;
            }
            if is_lnk {
                flags |= FLAG_LNK;
            }

            let mtime = if r.mtime_mins > 0 {
                r.mtime_mins
            } else {
                now_unix_mins()
            };

            // 若同一 FRN 已存在（改名/移动/重触），原地更新节点复用 idx（保证子目录 parent_idx 不断链！）
            if let Some(existing_idx) = store.lookup_frn_idx(key) {
                let existing_node = store.nodes[existing_idx as usize];
                let was_deleted = (existing_node.flags() & FLAG_DELETED) != 0;
                let is_anchor = store.full_paths.contains_key(&existing_idx);
                let same_parent = is_anchor || existing_node.parent_idx == parent_idx;
                let same_name = store.name_of(&existing_node) == disp;

                // 名称、父目录与存活状态均未变：仅原地刷新 4 字节 mtime，0 字节追加 arena、不标脏重写快照！
                if !was_deleted && same_parent && same_name {
                    if let Some(mt) = store.mtimes.get_mut(existing_idx as usize) {
                        *mt = mtime;
                    }
                    continue;
                }

                let name_off = store.name_arena.len() as u32;
                let nb = disp.as_bytes();
                let nl = nb.len().min(u16::MAX as usize);
                store.name_arena.extend_from_slice(&nb[..nl]);

                let py_off = store.append_py(&py_enc);
                let char_mask = compute_node_mask(disp, &py_enc, "", has_cjk);

                let node = &mut store.nodes[existing_idx as usize];
                node.char_mask = char_mask;
                if !is_anchor {
                    node.parent_idx = parent_idx;
                }
                node.name_off = name_off;
                node.name_len = nl as u16;
                node.py_off = py_off;
                node.flags_vol = ArenaNode::pack_flags_vol(flags, r.vol);
                if let Some(mt) = store.mtimes.get_mut(existing_idx as usize) {
                    *mt = mtime;
                }
                if was_deleted {
                    store.live_count += 1;
                }
            } else {
                store.push_node(
                    key,
                    parent_idx,
                    r.vol,
                    disp,
                    &py_enc,
                    mtime,
                    flags,
                    None,
                    None,
                    true,
                );
            }
            changed = true;
        }
    }
    changed
}

fn apply_usn_deletes(data: &[u8], store_ref: &Arc<RwLock<ArenaStore>>) -> bool {
    if data.len() < 16 {
        return false;
    }
    let mut changed = false;
    if let Ok(mut store) = store_ref.write() {
        let mut off = 0usize;
        while off + 16 <= data.len() {
            let vol = data[off];
            let rec_num = u64::from_le_bytes([
                data[off + 8],
                data[off + 9],
                data[off + 10],
                data[off + 11],
                data[off + 12],
                data[off + 13],
                data[off + 14],
                data[off + 15],
            ]);
            off += 16;
            let key = make_frn_key(vol, rec_num);
            store.excluded_dir_keys.remove(&key);
            if let Some(idx) = store.lookup_frn_idx(key) {
                let node = &mut store.nodes[idx as usize];
                if (node.flags() & FLAG_DELETED) == 0 {
                    node.flags_vol |= FLAG_DELETED;
                    store.live_count = store.live_count.saturating_sub(1);
                    changed = true;
                }
            }
        }
    }
    changed
}

// ============================================================================
// 免权限降级引擎（未装 MFT 服务时自动走 WalkDir -> 同一套 24B ArenaStore）
// ============================================================================

fn build_store_via_walkdir(cfg: &AppConfig) -> ArenaStore {
    let roots: Vec<String> = cfg.index_roots.clone();
    let excludes: HashSet<String> = cfg.exclude_dirs.iter().map(|s| s.to_lowercase()).collect();
    let max_depth = cfg.max_depth.max(2);

    struct WalkItem {
        disp: String,
        path: String,
        lower_path: String,
        py_enc: String,
        flags: u16,
    }

    let collected: Vec<WalkItem> = roots
        .par_iter()
        .flat_map_iter(|root| {
            let root_path = PathBuf::from(root);
            if !root_path.exists() {
                return Vec::new();
            }
            let mut local = Vec::with_capacity(2048);
            let walker = WalkDir::new(&root_path)
                .max_depth(max_depth)
                .follow_links(false)
                .into_iter()
                .filter_entry(|e| {
                    if e.depth() == 0 {
                        return true;
                    }
                    let name = e.file_name().to_string_lossy();
                    let low = name.to_lowercase();
                    if excludes.contains(&low) {
                        return false;
                    }
                    if e.file_type().is_dir() && low.starts_with('.') && low != ".gemini" {
                        return false;
                    }
                    true
                });

            for dent in walker.filter_map(|e| e.ok()) {
                if dent.depth() == 0 {
                    continue;
                }
                let is_dir = dent.file_type().is_dir();
                let raw_name = dent.file_name().to_string_lossy();
                if !is_dir && is_os_placeholder_file(&raw_name) {
                    continue;
                }
                let is_lnk = !is_dir && eq_ignore_ascii_ext(&raw_name, ".lnk");
                if is_lnk && is_junk_lnk(&raw_name) {
                    continue;
                }
                let disp = if is_lnk {
                    raw_name[..raw_name.len() - 4].trim().to_string()
                } else {
                    raw_name.to_string()
                };
                if disp.is_empty() {
                    continue;
                }
                let path_str = dent.path().to_string_lossy().to_string();
                let lower_path = path_str.to_lowercase();
                let has_cjk = has_non_ascii(&disp);
                let py_enc = if has_cjk {
                    encode_pinyin(&disp)
                } else {
                    String::new()
                };
                let mut flags = 0u16;
                if is_dir {
                    flags |= FLAG_DIR;
                } else if is_app_ext_fast(&raw_name) {
                    flags |= FLAG_APP;
                }
                if has_cjk {
                    flags |= FLAG_CJK;
                }
                if is_lnk {
                    flags |= FLAG_LNK;
                }
                local.push(WalkItem {
                    disp,
                    path: path_str,
                    lower_path,
                    py_enc,
                    flags,
                });
            }
            local
        })
        .collect();

    let mut store = ArenaStore::new_empty();
    let mut seen = HashSet::with_capacity(collected.len() + 512);
    store.append_builtin_and_extra_apps(&mut seen);

    for item in collected {
        if !seen.insert(item.lower_path.clone()) {
            continue;
        }
        let idx = store.push_node(
            0,
            NO_PARENT,
            0,
            &item.disp,
            &item.py_enc,
            0,
            item.flags,
            Some(item.path),
            None,
            false,
        );
        store
            .walk_path_to_idx
            .insert(item.lower_path.into_boxed_str(), idx);
    }

    store.shrink_to_fit();
    store
}

/// 启动后台 ReadDirectoryChangesW 实时增量监听线程（仅在未启用 MFT/USN 服务时工作）
pub fn spawn_fs_watchers(index: FileIndex, cfg: &AppConfig) {
    let excludes: Arc<HashSet<String>> =
        Arc::new(cfg.exclude_dirs.iter().map(|s| s.to_lowercase()).collect());

    for root in cfg.index_roots.clone() {
        let p = PathBuf::from(&root);
        if !p.exists() {
            continue;
        }
        let idx = index.clone();
        let ex = Arc::clone(&excludes);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1500));
            if idx.mft_listener_active.load(Ordering::Relaxed) {
                return;
            }
            watch_dir_win32(&p, idx, ex);
        });
    }
}

fn watch_dir_win32(root: &Path, index: FileIndex, excludes: Arc<HashSet<String>>) {
    use windows::Win32::Storage::FileSystem::{
        ReadDirectoryChangesW, FILE_ACTION_ADDED, FILE_ACTION_REMOVED,
        FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
        FILE_NOTIFY_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let wide = to_wide(&root.to_string_lossy());
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    };
    let Ok(handle) = handle else {
        return;
    };

    let mut buffer = vec![0u8; 64 * 1024];
    let notify_filter = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME;

    loop {
        if index.mft_listener_active.load(Ordering::Relaxed) {
            break;
        }
        let mut bytes_returned: u32 = 0;
        let ok = unsafe {
            ReadDirectoryChangesW(
                handle,
                buffer.as_mut_ptr() as *mut _,
                buffer.len() as u32,
                true,
                notify_filter,
                Some(&mut bytes_returned),
                None,
                None,
            )
            .is_ok()
        };
        if !ok || bytes_returned == 0 {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }

        let mut offset = 0usize;
        while offset < bytes_returned as usize {
            let info = unsafe { &*(buffer.as_ptr().add(offset) as *const FILE_NOTIFY_INFORMATION) };
            let name_len = (info.FileNameLength as usize) / 2;
            let name_slice =
                unsafe { std::slice::from_raw_parts(info.FileName.as_ptr(), name_len) };
            let rel = String::from_utf16_lossy(name_slice);

            let skip = rel
                .split('\\')
                .any(|seg| excludes.contains(&seg.to_lowercase()));
            if !skip {
                let full = root.join(&rel);
                match info.Action {
                    FILE_ACTION_ADDED | FILE_ACTION_RENAMED_NEW_NAME => {
                        index.upsert_path(&full);
                    }
                    FILE_ACTION_REMOVED | FILE_ACTION_RENAMED_OLD_NAME => {
                        index.remove_path(&full);
                    }
                    _ => {}
                }
            }
            if info.NextEntryOffset == 0 {
                break;
            }
            offset += info.NextEntryOffset as usize;
        }
    }

    unsafe {
        let _ = CloseHandle(handle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_arena_node_is_24_bytes() {
        assert_eq!(std::mem::size_of::<ArenaNode>(), 24);
    }

    #[test]
    fn test_pinyin_ime_prediction_matching() {
        let enc = encode_pinyin("智马自动化项目");
        for q in [
            "zhima",
            "zhi'ma",
            "zhi ma",
            "zhm",
            "zm",
            "zhim",
            "智m",
            "zhimazdh",
            "zmzdh",
        ] {
            assert!(
                match_pinyin_query(q, "智马自动化项目", &enc).is_some(),
                "failed to match query: {}",
                q
            );
        }

        let enc2 = encode_pinyin("机械臂工程");
        for q in ["jxb", "jixiebi", "ji'xie'bi", "jixb", "jxbi", "机xb", "jixieb"] {
            assert!(
                match_pinyin_query(q, "机械臂工程", &enc2).is_some(),
                "failed to match query: {}",
                q
            );
        }

        let enc3 = encode_pinyin("重庆工厂");
        assert!(match_pinyin_query("chongqing", "重庆工厂", &enc3).is_some());
        assert!(match_pinyin_query("zhongqing", "重庆工厂", &enc3).is_some());
        assert!(match_pinyin_query("cqgc", "重庆工厂", &enc3).is_some());
        assert!(is_py_initial_subsequence("zqgc", &enc3));
    }

    #[test]
    fn test_builtin_system_tools_search() {
        let idx = FileIndex::new();
        let cfg = AppConfig::generate_default();
        let rec = RecentStore::default();

        for (q, expect_sub) in [
            ("jsq", "计算器"),
            ("calc", "计算器"),
            ("计算器", "计算器"),
            ("kzmb", "控制面板"),
            ("control", "控制面板"),
            ("控制面板", "控制面板"),
            ("wl", "网络"),
            ("ncpa", "网络连接"),
            ("sbglq", "设备管理器"),
            ("rwglq", "任务管理器"),
        ] {
            let hits = idx.search(q, &cfg, &rec, false, 10);
            assert!(
                hits.iter().any(|h| h.name.contains(expect_sub)),
                "query '{}' did not match '{}', got: {:?}",
                q,
                expect_sub,
                hits.iter().map(|h| &h.name).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn test_custom_root_scoping_depth8_and_qjc_roundtrip() {
        let mut raw_recs = Vec::new();
        let mut raw_names = Vec::new();
        let entries: &[(u8, u64, u64, bool, &str)] = &[
            // C:\Users\Alice\Desktop\Projects\控制器.dll （验证自定义子目录锚点 + 保留 .dll 全部真实文件）
            (b'C', 10, ROOT_RECORD, true, "Users"),
            (b'C', 11, 10, true, "Alice"),
            (b'C', 12, 11, true, "Desktop"),
            (b'C', 13, 12, true, "Projects"),
            (b'C', 14, 13, false, "控制器.dll"),
            // C:\Unselected\secret.txt （不在 index_roots 内，必须排除！）
            (b'C', 20, ROOT_RECORD, true, "Unselected"),
            (b'C', 21, 20, false, "secret_outside.txt"),
            // D:\ 整盘第 8 层文件 + node_modules 剪枝
            (b'D', 100, ROOT_RECORD, true, "OneDrive"),
            (b'D', 101, 100, true, "WorkDocs"),
            (b'D', 102, 101, true, "Automation"),
            (b'D', 103, 102, true, "MotionSDK"),
            (b'D', 104, 103, true, "工控资料"),
            (b'D', 105, 104, true, "运动控制培训"),
            (b'D', 106, 105, true, "NC PTP 讲解PPT"),
            (b'D', 107, 106, false, "运动控制.pptx"),
            (b'D', 200, ROOT_RECORD, true, "node_modules"),
            (b'D', 201, 200, false, "junk_运动控制.js"),
        ];
        for &(vol, rec, parent, is_dir, name) in entries {
            let off = raw_names.len() as u32;
            raw_names.extend_from_slice(name.as_bytes());
            raw_recs.push(RawMftRec {
                rec_num: rec,
                parent_num: parent,
                mtime_mins: now_unix_mins(),
                name_off: off,
                name_len: name.len() as u16,
                vol,
                is_dir,
            });
        }

        let mut cfg = AppConfig::generate_default();
        cfg.index_roots = vec![r"C:\Users\Alice\Desktop".into(), r"D:\".into()];
        let scope_hash = compute_scope_hash(&cfg);
        let excludes = build_mft_exclude_set(&cfg);
        let cursors = vec![
            VolUsnCursor {
                vol: b'C',
                journal_id: 111,
                next_usn: 222,
            },
            VolUsnCursor {
                vol: b'D',
                journal_id: 333,
                next_usn: 444,
            },
        ];

        let store =
            build_arena_from_mft(&raw_recs, &raw_names, &cfg, &excludes, cursors.clone(), scope_hash);

        // 往返序列化到临时 index.qjc 再加载，验证 100% 无损一致！
        let tmp_qjc = std::env::temp_dir().join("quick_jump_test_v2.qjc");
        store.save_to_file(&tmp_qjc).expect("save qjc");
        let vol_hashes = compute_vol_scope_hashes(&cfg);
        let loaded =
            ArenaStore::load_from_file(&tmp_qjc, scope_hash, &vol_hashes).expect("load qjc");
        let _ = fs::remove_file(&tmp_qjc);
        assert_eq!(loaded.vol_cursors, cursors);
        assert_eq!(loaded.vol_scope_hashes, vol_hashes);
        assert_eq!(loaded.live_count, store.live_count);

        let idx = FileIndex {
            store: Arc::new(RwLock::new(loaded)),
            is_scanning: Arc::new(AtomicBool::new(false)),
            backend: Arc::new(AtomicU8::new(IndexBackend::NtfsMft as u8)),
            mft_listener_active: Arc::new(AtomicBool::new(true)),
            session_gen: Arc::new(AtomicU64::new(1)),
            active_pipe_handle: Arc::new(AtomicIsize::new(0)),
            snapshot_dirty: Arc::new(AtomicBool::new(false)),
            event_tx: Arc::new(RwLock::new(None)),
        };
        let rec = RecentStore::default();

        // 1. 第 8 层文件（含正序/倒序多词）全部命中，node_modules 被剪枝
        for q in ["ydkz", "yundongkongzhi", "运动控制", "工控资料 运动控制", "运动控制 工控资料"] {
            let hits = idx.search(q, &cfg, &rec, false, 10);
            assert!(
                hits.iter()
                    .any(|h| h.target.ends_with(r"NC PTP 讲解PPT\运动控制.pptx")),
                "query '{}' missed depth-8 file! got: {:?}",
                q,
                hits.iter().map(|h| &h.target).collect::<Vec<_>>()
            );
            assert!(!hits.iter().any(|h| h.name.contains("junk_")));
        }

        // 2. 自定义子目录锚点路径还原精确，且 .dll 真实文件完整保留
        let dll_hits = idx.search("控制器.dll", &cfg, &rec, false, 10);
        assert!(
            dll_hits
                .iter()
                .any(|h| h.target.eq_ignore_ascii_case(r"C:\Users\Alice\Desktop\Projects\控制器.dll")),
            "custom root anchor path wrong: {:?}",
            dll_hits.iter().map(|h| &h.target).collect::<Vec<_>>()
        );

        // 3. 范围外目录被精准排除
        assert!(idx.search("secret_outside", &cfg, &rec, false, 10).is_empty());

        // 4. USN 删除普通文件（走 8B vol_file_frns 二分查找！）立即可见
        let mut del_payload = Vec::new();
        del_payload.push(b'C');
        del_payload.extend_from_slice(&[0u8; 7]);
        del_payload.extend_from_slice(&14u64.to_le_bytes());
        assert!(apply_usn_deletes(&del_payload, &idx.store));
        assert!(idx.search("控制器.dll", &cfg, &rec, false, 10).is_empty());
    }

    #[test]
    fn test_per_volume_differential_merge_preserves_unchanged_drive() {
        let build_raw = |entries: &[(u8, u64, u64, bool, &str)]| {
            let mut raw_recs = Vec::new();
            let mut raw_names = Vec::new();
            for &(vol, rec, parent, is_dir, name) in entries {
                let off = raw_names.len() as u32;
                raw_names.extend_from_slice(name.as_bytes());
                raw_recs.push(RawMftRec {
                    rec_num: rec,
                    parent_num: parent,
                    mtime_mins: now_unix_mins(),
                    name_off: off,
                    name_len: name.len() as u16,
                    vol,
                    is_dir,
                });
            }
            (raw_recs, raw_names)
        };

        let c_entries: &[(u8, u64, u64, bool, &str)] = &[
            (b'C', 10, ROOT_RECORD, true, "Users"),
            (b'C', 11, 10, true, "Alice"),
            (b'C', 12, 11, true, "Desktop"),
            (b'C', 13, 12, true, "Projects"),
            (b'C', 14, 13, false, "控制器.dll"),
            (b'C', 30, 11, true, ".workspace"),
            (b'C', 31, 30, true, "sessions"),
            (b'C', 32, 31, false, "task_notes.json"),
        ];
        let d_entries: &[(u8, u64, u64, bool, &str)] = &[
            (b'D', 100, ROOT_RECORD, true, "OneDrive"),
            (b'D', 101, 100, true, "工控资料"),
            (b'D', 102, 101, false, "运动控制.pptx"),
        ];

        let mut all_entries = Vec::new();
        all_entries.extend_from_slice(c_entries);
        all_entries.extend_from_slice(d_entries);
        let (all_recs, all_names) = build_raw(&all_entries);

        let mut cfg1 = AppConfig::generate_default();
        cfg1.index_roots = vec![r"C:\Users\Alice\Desktop".into(), r"D:\".into()];
        let excludes = build_mft_exclude_set(&cfg1);
        let cursors = vec![
            VolUsnCursor {
                vol: b'C',
                journal_id: 1,
                next_usn: 100,
            },
            VolUsnCursor {
                vol: b'D',
                journal_id: 2,
                next_usn: 200,
            },
        ];

        // 1. 初始建立 C + D 索引
        let store1 = build_arena_from_mft(
            &all_recs,
            &all_names,
            &cfg1,
            &excludes,
            cursors.clone(),
            compute_scope_hash(&cfg1),
        );

        // 2. 仅新增 C:\Users\Alice\.workspace，且仅喂入 C: 原始记录（D: 0 条输入，走内存差分复用！）
        let mut cfg2 = cfg1.clone();
        cfg2.index_roots.push(r"C:\Users\Alice\.workspace".into());
        let vh1 = compute_vol_scope_hashes(&cfg1);
        let vh2 = compute_vol_scope_hashes(&cfg2);
        assert_ne!(
            vh1.iter().find(|&&(v, _)| v == b'C'),
            vh2.iter().find(|&&(v, _)| v == b'C')
        );
        assert_eq!(
            vh1.iter().find(|&&(v, _)| v == b'D'),
            vh2.iter().find(|&&(v, _)| v == b'D')
        );

        let (c_only_recs, c_only_names) = build_raw(c_entries);
        let mut retained = HashSet::new();
        retained.insert(b'D');

        let store2 = build_arena_from_mft_with_retained(
            &c_only_recs,
            &c_only_names,
            &cfg2,
            &excludes,
            cursors.clone(),
            compute_scope_hash(&cfg2),
            &vh2,
            Some((&store1, &retained)),
        );

        // 验证合并后 D: 深层路径与 C:\Users\Alice\.workspace 新目录均完整可搜，且 D: USN 删除依然有效
        let idx2 = FileIndex {
            store: Arc::new(RwLock::new(store2)),
            is_scanning: Arc::new(AtomicBool::new(false)),
            backend: Arc::new(AtomicU8::new(IndexBackend::NtfsMft as u8)),
            mft_listener_active: Arc::new(AtomicBool::new(true)),
            session_gen: Arc::new(AtomicU64::new(2)),
            active_pipe_handle: Arc::new(AtomicIsize::new(0)),
            snapshot_dirty: Arc::new(AtomicBool::new(false)),
            event_tx: Arc::new(RwLock::new(None)),
        };
        let rec = RecentStore::default();

        let ws_hits = idx2.search("task_notes.json", &cfg2, &rec, false, 10);
        assert!(
            ws_hits
                .iter()
                .any(|h| h.target.eq_ignore_ascii_case(r"C:\Users\Alice\.workspace\sessions\task_notes.json")),
            "new C: dot-root missing: {:?}",
            ws_hits.iter().map(|h| &h.target).collect::<Vec<_>>()
        );

        let d_hits = idx2.search("工控资料 运动控制", &cfg2, &rec, false, 10);
        assert!(
            d_hits
                .iter()
                .any(|h| h.target.eq_ignore_ascii_case(r"D:\OneDrive\工控资料\运动控制.pptx")),
            "retained D: path broken: {:?}",
            d_hits.iter().map(|h| &h.target).collect::<Vec<_>>()
        );

        // 3. 验证移除整个 D:\（raw_recs 为空，retained = {C}），0 磁盘扫描毫秒级裁除 D:
        let mut cfg3 = cfg2.clone();
        cfg3.index_roots.retain(|r| !r.starts_with("D:"));
        let vh3 = compute_vol_scope_hashes(&cfg3);
        let mut retained_c = HashSet::new();
        retained_c.insert(b'C');
        let store3 = {
            let g = idx2.store.read().unwrap();
            build_arena_from_mft_with_retained(
                &[],
                &[],
                &cfg3,
                &excludes,
                cursors,
                compute_scope_hash(&cfg3),
                &vh3,
                Some((&*g, &retained_c)),
            )
        };
        let idx3 = FileIndex {
            store: Arc::new(RwLock::new(store3)),
            is_scanning: Arc::new(AtomicBool::new(false)),
            backend: Arc::new(AtomicU8::new(IndexBackend::NtfsMft as u8)),
            mft_listener_active: Arc::new(AtomicBool::new(true)),
            session_gen: Arc::new(AtomicU64::new(3)),
            active_pipe_handle: Arc::new(AtomicIsize::new(0)),
            snapshot_dirty: Arc::new(AtomicBool::new(false)),
            event_tx: Arc::new(RwLock::new(None)),
        };
        assert!(idx3.search("运动控制.pptx", &cfg3, &rec, false, 10).is_empty());
        assert!(!idx3.search("task_notes.json", &cfg3, &rec, false, 10).is_empty());

        // 4. 验证 retained 的 D: 文件在 idx2 中走 USN 删除也能通过紧凑 VolFileFrns 命中
        let mut del_d = Vec::new();
        del_d.push(b'D');
        del_d.extend_from_slice(&[0u8; 7]);
        del_d.extend_from_slice(&102u64.to_le_bytes());
        assert!(apply_usn_deletes(&del_d, &idx2.store));
        assert!(idx2.search("运动控制.pptx", &cfg2, &rec, false, 10).is_empty());
    }

    #[test]
    #[ignore]
    fn bench_mft_v2_real_disk() {
        let (tx, _rx) = flume::unbounded();
        crate::icons::init_icon_worker(tx);
        std::thread::sleep(Duration::from_millis(60));
        let (cfg, _) = AppConfig::load_or_create();
        let rec = RecentStore::load();

        // 1. 强制冷扫（测量单遍裸读 $MFT + 24B 打包 + index.qjc 写盘耗时）
        let idx = FileIndex::new();
        let t_cold = Instant::now();
        idx.rebuild_async(&cfg);
        std::thread::sleep(Duration::from_millis(30));
        while idx.is_scanning() {
            std::thread::sleep(Duration::from_millis(10));
        }
        println!(
            "COLD_SCAN ({:?}): {} items in {:.1} ms",
            idx.backend(),
            idx.count(),
            t_cold.elapsed().as_secs_f64() * 1000.0
        );

        // 2. 热启动（测量 index.qjc 加载 + CMD_RESUME_USN 毫秒级续传）
        let idx_warm = FileIndex::new();
        let t_warm = Instant::now();
        let scope = compute_scope_hash(&cfg);
        let vol_hashes = compute_vol_scope_hashes(&cfg);
        let loaded = ArenaStore::load_from_file(&snapshot_cache_path(), scope, &vol_hashes)
            .expect("snapshot cache should exist after cold scan");
        let load_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
        println!(
            "QJC_LOAD: {} items (nodes={} name={}MB py={}MB) in {:.1} ms",
            loaded.live_count,
            loaded.nodes.len(),
            loaded.name_arena.len() as f64 / 1048576.0,
            loaded.py_arena.len() as f64 / 1048576.0,
            load_ms
        );
        drop(loaded);

        let t_resume = Instant::now();
        idx_warm.start_or_resume_async(&cfg);
        std::thread::sleep(Duration::from_millis(50));
        while idx_warm.is_scanning() {
            std::thread::sleep(Duration::from_millis(10));
        }
        println!(
            "WARM_START_READY ({:?}): {} items in {:.1} ms",
            idx_warm.backend(),
            idx_warm.count(),
            t_resume.elapsed().as_secs_f64() * 1000.0
        );

        // 3. 多维度真盘检索延迟测试（含深层文件与图标 0ms UI 校验）
        for q in ["a", "w", "d", "z", "jsq", "calc", "readme"] {
            let ts = Instant::now();
            let hits = idx.search(q, &cfg, &rec, false, 20);
            let search_ms = ts.elapsed().as_secs_f64() * 1000.0;
            let ti = Instant::now();
            for h in hits.iter().take(12) {
                let _ = crate::icons::get_icon(&h.target, &h.kind);
            }
            let icon_ms = ti.elapsed().as_secs_f64() * 1000.0;
            let top1 = hits
                .first()
                .map(|h| format!("{} [{}]", h.name, h.target))
                .unwrap_or_else(|| "<none>".into());
            println!(
                "q={:<14} search={:6.2}ms  icons={:5.3}ms  hits={:2}  top1={}",
                q,
                search_ms,
                icon_ms,
                hits.len(),
                top1
            );
        }
    }

    #[test]
    #[ignore]
    fn bench_scope_diff_real_disk() {
        let (cfg, _) = AppConfig::load_or_create();
        let (tx, rx) = flume::unbounded();

        let idx = FileIndex::new();
        idx.set_event_tx(tx);

        // 1. 热加载现有 index.qjc
        let t_warm = Instant::now();
        idx.start_or_resume_async(&cfg);
        let ev1 = rx.recv_timeout(Duration::from_secs(10)).expect("warm IndexUpdated");
        assert!(matches!(ev1, crate::win32_bridge::AppEvent::IndexUpdated));
        println!(
            "WARM_LOAD: {:?} count={} in {:.1} ms",
            idx.backend(),
            idx.count(),
            t_warm.elapsed().as_secs_f64() * 1000.0
        );
        std::thread::sleep(Duration::from_millis(200));
        while rx.try_recv().is_ok() {}

        // 2. 新增一个临时 C 盘目录，走 update_scope_async（仅扫 C 盘，未改动磁盘 0 磁盘 I/O）
        let temp_root = std::env::temp_dir().to_string_lossy().to_string();
        let mut cfg_plus = cfg.clone();
        cfg_plus.index_roots.push(temp_root);
        let t_add = Instant::now();
        idx.update_scope_async(&cfg_plus);
        let ev2 = rx
            .recv_timeout(Duration::from_secs(25))
            .expect("add-dir IndexUpdated within 25s");
        assert!(matches!(ev2, crate::win32_bridge::AppEvent::IndexUpdated));
        println!(
            "ADD_C_DIR_DIFF: {:?} count={} scanning={} in {:.1} ms",
            idx.backend(),
            idx.count(),
            idx.is_scanning(),
            t_add.elapsed().as_secs_f64() * 1000.0
        );
        assert!(!idx.is_scanning());
        assert_eq!(idx.backend(), IndexBackend::NtfsMft);

        // 3. 恢复原配置，刷回干净 index.qjc
        let t_restore = Instant::now();
        idx.update_scope_async(&cfg);
        let ev3 = rx
            .recv_timeout(Duration::from_secs(25))
            .expect("restore IndexUpdated within 25s");
        assert!(matches!(ev3, crate::win32_bridge::AppEvent::IndexUpdated));
        println!(
            "RESTORE_C_DIR_DIFF: {:?} count={} in {:.1} ms",
            idx.backend(),
            idx.count(),
            t_restore.elapsed().as_secs_f64() * 1000.0
        );
        std::thread::sleep(Duration::from_millis(300));
    }
}
