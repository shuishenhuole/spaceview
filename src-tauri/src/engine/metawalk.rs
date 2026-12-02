//! 元数据遍历器:只消费「目录枚举本身带回来的元数据」(名字 / 大小 / 类型),
//! 不再对每个文件单独做一次 stat。
//!
//! 为什么不用 jwalk:
//! `jwalk::DirEntry::metadata()` 内部是 `fs::symlink_metadata(path)`,
//! 也就是**每个文件都要按路径重新打开一次**(Windows 上是 CreateFileW +
//! 查询句柄信息)。磁盘分析器里真正贵的就是这一步:目录枚举一次能拿到成百上千
//! 条记录,而逐个打开文件会把廉价顺序读变成海量随机元数据操作,
//! 还会让杀毒软件逐个文件介入。
//!
//! 而 std 的 `fs::read_dir` 在 Windows 上把 `WIN32_FIND_DATAW` 直接缓存在
//! `DirEntry` 里,`DirEntry::metadata()` 只是纯内存字段读取(零系统调用);
//! 在 macOS / Linux 上则是枚举后必需的 lstat,无法再省。因此本模块直接用
//! `fs::read_dir` 做枚举,不引入任何平台 FFI。
//!
//! 并行策略(与树的构建解耦):
//! - worker 线程只负责「把目录读成一批元数据」,互不共享可变状态;
//! - 目录节点的分配、父子挂接、TopN 与扩展名统计全部留在消费线程,
//!   树结构保持单写,不需要任何锁;
//! - 结果通道有界,消费端跟不上时 worker 自然阻塞,形成背压。

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// 栈上扩展名缓冲上限(常见扩展名远小于该长度)
pub const MAX_EXT_LEN: usize = 24;

/// 无扩展名文件的统计键。固定字面量,展示层再翻译,
/// 避免语言切换破坏键匹配(与旧实现保持一致)。
pub const NO_EXT: &str = "(无扩展名)";

/// 结果通道容量:一次批次通常只对应一个目录,容量太大只会多占内存。
const BATCH_QUEUE: usize = 128;

/// 单个目录项的元数据。
/// 定长结构 + 栈上扩展名,避免每个文件一次字符串分配。
pub struct MetaEntry {
    pub is_dir: bool,
    pub size: u64,
    ext: [u8; MAX_EXT_LEN],
    ext_len: u8,
    /// 扩展名过长或含非 ASCII 字符,没能在栈上完成小写化
    ext_overflow: bool,
    /// 名字:目录必有;文件仅在「可能进入 TopN」时才保留,省下百万级路径的内存
    pub name: Option<OsString>,
}

impl MetaEntry {
    fn dir(name: OsString) -> Self {
        MetaEntry {
            is_dir: true,
            size: 0,
            ext: [0; MAX_EXT_LEN],
            ext_len: 0,
            ext_overflow: false,
            name: Some(name),
        }
    }

    fn file(name: OsString, size: u64, top_floor: u64) -> Self {
        let (ext, ext_len, ext_overflow) = ext_of(&name);
        MetaEntry {
            is_dir: false,
            size,
            ext,
            ext_len,
            ext_overflow,
            // 堆没满时 top_floor 为 0,所有文件都保留名字;
            // 堆满后只有不小于当前最小值的文件才需要完整路径
            name: (ext_overflow || size >= top_floor).then_some(name),
        }
    }

    /// 把统计用的扩展名键写进复用缓冲(无扩展名写 `NO_EXT`)。
    /// 已存在的扩展名零分配,只有新键才在调用方 `clone()`。
    pub fn write_ext_key(&self, buf: &mut String) {
        buf.clear();
        if !self.ext_overflow {
            if self.ext_len == 0 {
                buf.push_str(NO_EXT);
            } else {
                // 小写化时已确认全为 ASCII,这里的转换不会失败
                buf.push_str(std::str::from_utf8(&self.ext[..self.ext_len as usize]).unwrap_or(""));
            }
            return;
        }
        // 极端扩展名:退回按完整名字求值(超长 / 含非 ASCII)
        match self.name.as_deref().and_then(|n| Path::new(n).extension()) {
            Some(x) => buf.push_str(&x.to_string_lossy().to_lowercase()),
            None => buf.push_str(NO_EXT),
        }
    }
}

/// 取出小写扩展名:`(缓冲, 长度, 是否溢出)`。
/// 溢出时由调用方按完整名字回退,保证统计不丢项。
fn ext_of(name: &OsStr) -> ([u8; MAX_EXT_LEN], u8, bool) {
    let mut buf = [0u8; MAX_EXT_LEN];
    let Some(ext) = Path::new(name).extension() else {
        return (buf, 0, false);
    };
    let bytes = ext.as_encoded_bytes();
    if bytes.len() > MAX_EXT_LEN || bytes.iter().any(|b| !b.is_ascii()) {
        return (buf, 0, true);
    }
    for (slot, b) in buf.iter_mut().zip(bytes.iter()) {
        *slot = b.to_ascii_lowercase();
    }
    (buf, bytes.len() as u8, false)
}

/// 单个文件计入磁盘用量的字节数。
/// macOS 的 APFS 上逻辑长度(len)与实际占用可能相差极大(稀疏文件如 Docker.raw、
/// 压缩文件、克隆文件),按 st_blocks 统计才与 Finder「占用」/du 口径一致;
/// 其他平台沿用逻辑长度(Windows 枚举返回的也是逻辑长度,与资源管理器一致)。
#[cfg(target_os = "macos")]
pub fn file_disk_size(meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.blocks().saturating_mul(512)
}

#[cfg(not(target_os = "macos"))]
pub fn file_disk_size(meta: &std::fs::Metadata) -> u64 {
    meta.len()
}

/// 一个目录的枚举结果
pub struct DirBatch {
    /// 该目录在 Tree 中的索引
    pub dir_idx: u32,
    /// 目录路径(用于拼子目录路径与 TopN 完整路径)
    pub dir_path: PathBuf,
    pub entries: Vec<MetaEntry>,
}

/// 一个目录读取失败(权限不足、删除中、坏扇区等)
pub struct DirError {
    pub dir_idx: u32,
    pub path: PathBuf,
}

struct Job {
    dir_idx: u32,
    path: PathBuf,
}

/// worker 与消费端共享的调度状态
struct Shared {
    /// 待枚举目录队列;由消费端填充(只有消费端知道目录的树索引)
    jobs: Mutex<VecDeque<Job>>,
    cv: Condvar,
    /// 消费端已结束(正常收尾或取消),worker 立即退出
    stop: AtomicBool,
    /// 与扫描主循环共享的取消标志(由 Tauri command 置位)
    cancel: Arc<AtomicBool>,
    /// 当前 TopN 堆的最小值(堆未满时为 0)
    top_floor: AtomicU64,
}

/// 并行元数据遍历器。
///
/// 用法:构造 → 循环 `next_batch()` → 为每个子目录 `push_job()`。
/// `next_batch()` 返回 `None` 表示全部目录都已处理完,或已被取消
/// (两者用外部的取消标志区分)。
pub struct MetaWalker {
    shared: Arc<Shared>,
    /// `Option` 是为了先丢弃接收端再 join,让阻塞在 send 上的 worker 立刻退出
    rx: Option<Receiver<Result<DirBatch, DirError>>>,
    workers: Vec<std::thread::JoinHandle<()>>,
    /// 已派发但尚未回传的目录数
    pending: usize,
    finished: bool,
}

impl MetaWalker {
    /// 启动 worker 并派发根目录任务
    pub fn new(root: PathBuf, root_idx: u32, cancel: Arc<AtomicBool>, workers: usize) -> Self {
        let shared = Arc::new(Shared {
            jobs: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
            cancel,
            top_floor: AtomicU64::new(0),
        });
        let (tx, rx) = sync_channel(BATCH_QUEUE);
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers.max(1) {
            let shared = Arc::clone(&shared);
            let tx = tx.clone();
            handles.push(std::thread::spawn(move || worker(shared, tx)));
        }
        // 主线程自己不需要发送端
        drop(tx);

        let mut walker = MetaWalker {
            shared,
            rx: Some(rx),
            workers: handles,
            pending: 0,
            finished: false,
        };
        walker.push_job(root_idx, root);
        walker
    }

    /// 派发一个目录给 worker 枚举
    pub fn push_job(&mut self, dir_idx: u32, path: PathBuf) {
        {
            let mut q = lock(&self.shared.jobs);
            q.push_back(Job { dir_idx, path });
        }
        self.pending += 1;
        // 上一批刚好把 pending 清零时 next_batch 会标记"已结束",
        // 但消费端往往在处理这批的过程中才发现新的子目录,必须撤销该标记
        self.finished = false;
        self.shared.cv.notify_one();
    }

    /// 更新「值得保留路径」的大小下限,减少小文件的 PathBuf 分配
    pub fn set_top_floor(&self, floor: u64) {
        self.shared.top_floor.store(floor, Ordering::Relaxed);
    }

    /// 取下一批结果。取消时立即返回 `None`,不依赖 worker 是否还在跑。
    pub fn next_batch(&mut self) -> Option<Result<DirBatch, DirError>> {
        if self.finished {
            return None;
        }
        loop {
            if self.shared.cancel.load(Ordering::Relaxed) {
                self.finished = true;
                return None;
            }
            let rx = self.rx.as_ref()?;
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(item) => {
                    self.pending = self.pending.saturating_sub(1);
                    if self.pending == 0 {
                        self.finished = true;
                    }
                    return Some(item);
                }
                // 超时只用于感知取消,正常等待继续
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    self.finished = true;
                    return None;
                }
            }
        }
    }

    /// 收尾:通知 worker 退出并等待线程结束(可重复调用)
    pub fn shutdown(&mut self) {
        // 必须在持锁状态下置位:否则 worker 可能刚判断完 stop 还没进入 wait,
        // 通知会丢失,join 就永远等不到
        {
            let _guard = lock(&self.shared.jobs);
            self.shared.stop.store(true, Ordering::SeqCst);
        }
        self.shared.cv.notify_all();
        // 先关接收端:阻塞在有界通道 send 上的 worker 会立即拿到 Err 退出
        self.rx = None;
        for h in self.workers.drain(..) {
            let _ = h.join();
        }
    }
}

impl Drop for MetaWalker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 互斥锁中毒时继续用内部数据:worker panic 不应把扫描整体带崩
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn worker(shared: Arc<Shared>, tx: SyncSender<Result<DirBatch, DirError>>) {
    loop {
        let job = {
            let mut q = lock(&shared.jobs);
            loop {
                if let Some(job) = q.pop_front() {
                    break Some(job);
                }
                if shared.stop.load(Ordering::Relaxed) || shared.cancel.load(Ordering::Relaxed) {
                    break None;
                }
                q = shared.cv.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        let Some(job) = job else { return };
        if shared.cancel.load(Ordering::Relaxed) {
            return;
        }
        let floor = shared.top_floor.load(Ordering::Relaxed);
        let item = match read_dir_meta(&job.path, floor) {
            Ok(entries) => Ok(DirBatch {
                dir_idx: job.dir_idx,
                dir_path: job.path,
                entries,
            }),
            Err(_) => Err(DirError {
                dir_idx: job.dir_idx,
                path: job.path,
            }),
        };
        // 发送失败说明消费端已关闭(取消),直接退出
        if tx.send(item).is_err() {
            return;
        }
    }
}

/// 枚举一个目录,只读取枚举结果自带的元数据。
///
/// 关键点:`entry.metadata()` 在 Windows 上读的是 `DirEntry` 里缓存的
/// `WIN32_FIND_DATAW`,不产生系统调用;这里没有任何「按路径再打开文件」的操作。
fn read_dir_meta(dir: &Path, top_floor: u64) -> io::Result<Vec<MetaEntry>> {
    // 目录项数量差异极大(几十到几十万),不预分配:交给 Vec 自然增长,
    // 避免大目录一次性预留过多内存
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let Ok(ft) = entry.file_type() else { continue };
        // 符号链接 / 重解析点不跟随:与旧的 follow_links(false) 行为一致,
        // 也能避免链接环把扫描拖进死循环
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        if ft.is_dir() {
            out.push(MetaEntry::dir(name));
            continue;
        }
        // 非普通文件(设备 / 管道 / socket)只占目录项,不计入大小
        if !ft.is_file() {
            continue;
        }
        // 枚举失败(文件刚被删除、权限不足)按 0 处理,不打断整批
        let Ok(meta) = entry.metadata() else { continue };
        out.push(MetaEntry::file(name, file_disk_size(&meta), top_floor));
    }
    Ok(out)
}

/// 供上层计算默认并行度:目录枚举是 IO 密集,线程过多反而抢不到队列。
pub fn default_workers() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(16)
}
