//! 后台扫描引擎:并行枚举目录元数据,构建目录节点 Arena,
//! 同时统计 TopN 大文件与扩展名占比。
//!
//! 与 UI 完全解耦:进度 / 每秒部分快照 / 完成结果通过 `on_event` 回调上报,
//! 由上层(Tauri commands)转成事件推给前端。
//!
//! 设计要点:
//! - 遍历走 `metawalk`:只用目录枚举自带的元数据(名字/大小/类型),
//!   不再对每个文件 `stat` 一次,这是全盘扫描快慢的分水岭
//! - 只为目录建立节点,文件只累加到直接父目录,最后做一次逆序自底向上聚合
//!   (父节点总是先于子节点入 Arena,因此逆序遍历即可完成聚合)
//! - 目录索引由消费线程分配并随任务下发,省掉「全路径 → 节点索引」的哈希表
//! - AccessDenied 等错误条目被收集为 denied 样本,不中断整体扫描
//! - 取消通过外部 Arc<AtomicBool>,消费循环每 50ms 感知一次
//! - macOS 特殊处理:文件按实际占用计(st_blocks)而非逻辑长度,
//!   避免稀疏/压缩/克隆文件把总量撑大

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::metawalk::{MAX_EXT_LEN, MetaWalker, default_workers};

/// 文件大小口径与平台相关(macOS 用块数),测试与外部模块沿用旧入口
pub use super::metawalk::file_disk_size;
use crate::engine::tree::{DirNode, ROOT, Tree};

pub const TOP_N_LIMIT: usize = 10_000;
const DENIED_SAMPLES: usize = 200;
/// 前端交互节流:进度每 500ms 推一次(原 200ms 过于频繁,IPC 会拖慢遍历)。
const TICK_INTERVAL: Duration = Duration::from_millis(500);
/// 部分快照更重(整棵树的克隆 + 聚合 + 序列化),基础间隔放宽到 1.2s;
/// 与 500ms 的进度 tick 共用同一个调度点,避免额外计时器检查。
const SNAPSHOT_INTERVAL: Duration = Duration::from_millis(1200);
/// 快照退避上限:即便单次构建很贵,也别让实时预览长时间停在旧数据上。
const MAX_SNAPSHOT_GAP: Duration = Duration::from_secs(8);
/// 快照里只带前端首屏能渲染的前 N 条大文件(前端 RENDER_LIMIT=1000),
/// 避免每秒克隆上万个 PathBuf、无谓加大 IPC 负载。
const SNAPSHOT_TOP_LIMIT: usize = 1_000;

/// 一个大文件命中记录
#[derive(Clone)]
pub struct FileHit {
    pub path: PathBuf,
    pub size: u64,
    pub dir_idx: u32, // 所在目录节点在 Tree 中的索引
}

/// 单个扩展名的统计:文件数 + 总字节
#[derive(Clone)]
pub struct ExtStat {
    pub ext: String,
    pub count: u64,
    pub bytes: u64,
}

/// 一次扫描的完整结果
#[derive(Clone)]
pub struct ScanResult {
    pub tree: Tree,
    pub top_files: Vec<FileHit>, // 按 size 降序,最多 TOP_N_LIMIT 条
    pub ext_stats: Vec<ExtStat>, // 按 bytes 降序
    pub denied: Vec<PathBuf>,    // 无权限路径样本(上限 200)
    pub total_files: u64,
    pub total_bytes: u64,
}

/// 扫描线程 → 上层的事件
pub enum ScanEvent {
    Tick {
        dirs: u64,
        files: u64,
        bytes: u64,
        cur: String,
    },
    /// 扫描过程中的部分快照(树已聚合、TopN/扩展名为当前值),供 UI 实时展示
    Snapshot(Box<ScanResult>),
    Done(Box<ScanResult>),
    Cancelled,
}

impl ScanResult {
    /// 一批路径已成功移到回收站后,一次性把内存模型同步到现实:
    /// 回减目录树大小、剔除 TopN、扣减扩展名统计与总计。
    ///
    /// 后台删除结束后调用本方法做一次批量更新,避免逐项线性查找造成的
    /// O(n²) 卡顿。
    pub fn apply_deleted(&mut self, deleted: &[PathBuf]) {
        if deleted.is_empty() {
            return;
        }
        let wanted: HashSet<&Path> = deleted.iter().map(|p| p.as_path()).collect();

        // 1) 文件命中:单次遍历 TopN,累计祖先回减与扩展名扣减
        let mut hit_paths: HashSet<PathBuf> = HashSet::new();
        let mut ext_delta: HashMap<String, (u64, u64)> = HashMap::new();
        let mut file_bytes = 0u64;
        let mut file_count = 0u64;
        for hit in &self.top_files {
            if !wanted.contains(hit.path.as_path()) {
                continue;
            }
            self.tree.subtract(hit.dir_idx, hit.size, 1);
            let ext = hit
                .path
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_else(|| "(无扩展名)".to_string());
            let entry = ext_delta.entry(ext).or_insert((0, 0));
            entry.0 += 1;
            entry.1 += hit.size;
            file_bytes += hit.size;
            file_count += 1;
            hit_paths.insert(hit.path.clone());
        }
        for st in &mut self.ext_stats {
            if let Some(&(count, bytes)) = ext_delta.get(&st.ext) {
                st.count = st.count.saturating_sub(count);
                st.bytes = st.bytes.saturating_sub(bytes);
            }
        }
        self.top_files.retain(|h| !hit_paths.contains(&h.path));
        self.total_bytes = self.total_bytes.saturating_sub(file_bytes);
        self.total_files = self.total_files.saturating_sub(file_count);

        // 2) 目录删除:剩余路径按路径找节点(一次全树遍历只建所需索引)
        let dir_paths: Vec<&PathBuf> = deleted.iter().filter(|p| !hit_paths.contains(*p)).collect();
        if dir_paths.is_empty() {
            return;
        }
        let dir_wanted: HashSet<&Path> = dir_paths.iter().map(|p| p.as_path()).collect();
        let mut index: HashMap<PathBuf, u32> = HashMap::new();
        for i in 0..self.tree.nodes.len() as u32 {
            let p = self.tree.dir_path(i);
            if dir_wanted.contains(p.as_path()) {
                index.insert(p, i);
            }
        }
        for p in dir_paths {
            if let Some(&idx) = index.get(p.as_path()) {
                let (size, files) = {
                    let n = &self.tree.nodes[idx as usize];
                    (n.size, n.file_count)
                };
                self.tree.remove_subtree(idx);
                self.total_bytes = self.total_bytes.saturating_sub(size);
                self.total_files = self.total_files.saturating_sub(files);
                // 被删目录下的文件若还在 TopN,一并剔除
                self.top_files.retain(|h| !h.path.starts_with(p));
            }
        }
    }
}

/// 克隆当前树并做自底向上聚合,得到"当前已扫描内容"的完整大小视图。
/// 扫描主循环中 node.size 只含直属文件,聚合放在克隆上进行,避免拖慢主遍历。
fn aggregate_snapshot(src: &Tree) -> Tree {
    let mut c = src.clone();
    for i in (1..c.nodes.len()).rev() {
        let (parent, size, count) = {
            let n = &c.nodes[i];
            (n.parent, n.size, n.file_count)
        };
        if let Some(p) = parent {
            let pn = &mut c.nodes[p as usize];
            pn.size += size;
            pn.file_count += count;
        }
    }
    c
}

/// TopN 堆元素:`(反向大小, 目录索引, 完整路径)`
type TopEntry = (Reverse<u64>, u32, PathBuf);

/// 从当前 TopN 堆与扩展名表构建部分结果(不消耗主数据结构)
#[allow(clippy::type_complexity)]
fn build_partial(
    tree: &Tree,
    top: &BinaryHeap<TopEntry>,
    exts: &HashMap<String, (u64, u64)>,
    denied: &Mutex<Vec<PathBuf>>,
    files: u64,
    bytes: u64,
) -> ScanResult {
    // 先按大小选出前 N 个引用(不克隆 PathBuf),再只为这 N 条生成快照记录。
    // 原实现 clone 整个 1 万条堆再排序,每次快照都要多做 9000 次路径分配。
    let mut ranked: Vec<(u64, u32, &PathBuf)> = top
        .iter()
        .map(|(Reverse(s), idx, path)| (*s, *idx, path))
        .collect();
    if ranked.len() > SNAPSHOT_TOP_LIMIT {
        ranked.select_nth_unstable_by(SNAPSHOT_TOP_LIMIT, |a, b| b.0.cmp(&a.0));
        ranked.truncate(SNAPSHOT_TOP_LIMIT);
    }
    let mut top_files: Vec<FileHit> = ranked
        .into_iter()
        .map(|(size, dir_idx, path)| FileHit {
            path: path.clone(),
            size,
            dir_idx,
        })
        .collect();
    top_files.sort_unstable_by(|a, b| b.size.cmp(&a.size));

    let mut ext_stats: Vec<ExtStat> = exts
        .iter()
        .map(|(ext, (count, bytes))| ExtStat {
            ext: ext.clone(),
            count: *count,
            bytes: *bytes,
        })
        .collect();
    ext_stats.sort_unstable_by(|a, b| b.bytes.cmp(&a.bytes));

    ScanResult {
        tree: aggregate_snapshot(tree),
        top_files,
        ext_stats,
        denied: denied.lock().unwrap_or_else(|p| p.into_inner()).clone(),
        total_files: files,
        total_bytes: bytes,
    }
}

/// 启动一次扫描(同步运行,应在工作线程中调用)。
/// cancel 置 true 后扫描在 50ms 内中止;paused 置 true 时暂停消费批次,
/// worker 把有界通道写满后自然停止推进。
pub fn run_scan<F: FnMut(ScanEvent)>(
    root: PathBuf,
    cancel: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    on_event: F,
) -> Result<(), String> {
    run(root, cancel, paused, on_event)
}

fn run<F: FnMut(ScanEvent)>(
    root: PathBuf,
    cancel: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    mut emit: F,
) -> Result<(), String> {
    if !root.is_dir() {
        return Err(format!("路径不存在或不是目录: {}", root.display()));
    }

    let denied: Mutex<Vec<PathBuf>> = Mutex::new(Vec::with_capacity(DENIED_SAMPLES));
    let mut tree = Tree::new(root.clone());
    // TopN 堆直接带目录索引:不再需要「全路径 → 节点索引」的哈希表,
    // 省掉数十万次 PathBuf 哈希与常驻内存。
    let mut top: BinaryHeap<TopEntry> = BinaryHeap::with_capacity(1024);
    let mut exts: HashMap<String, (u64, u64)> = HashMap::with_capacity(256);
    // 扩展名小写化的复用缓冲:只有遇到新扩展名时才分配 String。
    let mut ext_buf = String::with_capacity(MAX_EXT_LEN + 4);

    let mut walker = MetaWalker::new(root.clone(), ROOT, Arc::clone(&cancel), default_workers());
    // 本轮新发现的子目录,攒成一批统一下发,避免逐条加锁唤醒
    let mut new_jobs: Vec<(u32, PathBuf)> = Vec::with_capacity(64);

    let mut dirs: u64 = 1; // 根目录本身
    let mut files: u64 = 0;
    let mut bytes: u64 = 0;
    let mut cur = String::new();
    let mut last_tick = Instant::now();
    let mut last_snap = Instant::now();
    // 快照自适应间隔:构建一次快照(克隆整棵树 + TopN)的耗时随扫描规模增长,
    // 若仍按固定 1s 推送,超大目录(如整个 C:)下快照线程会长期满载,
    // 序列化/JSON 解析会把 WebView 主线程压死(表现为界面卡住、按钮点不动)。
    // 因此下一次快照至少间隔「基础间隔」与「上次构建耗时 × 12」中的较大者,
    // 并设 8s 上限,防止超大目录把实时预览冻住太久。
    let mut snap_gap = SNAPSHOT_INTERVAL;

    loop {
        // 暂停:不再消费批次,有界通道写满后 worker 自然停下,CPU 与磁盘一起让路
        while paused.load(Ordering::Relaxed) {
            if cancel.load(Ordering::Relaxed) {
                emit(ScanEvent::Cancelled);
                return Ok(());
            }
            thread::sleep(Duration::from_millis(100));
        }

        let Some(item) = walker.next_batch() else {
            // None 有两种来源:全部目录处理完毕,或被取消。
            // 取消时 next_batch 会主动返回,不依赖 worker 是否还在跑。
            if cancel.load(Ordering::Relaxed) {
                emit(ScanEvent::Cancelled);
                return Ok(());
            }
            break;
        };

        let batch = match item {
            Ok(batch) => batch,
            Err(err) => {
                // 打不开的目录(权限/占用/坏扇区):标记并记样本,不影响其他分支
                if let Some(node) = tree.nodes.get_mut(err.dir_idx as usize) {
                    node.denied = true;
                }
                let mut d = denied.lock().unwrap_or_else(|p| p.into_inner());
                if d.len() < DENIED_SAMPLES {
                    d.push(err.path);
                }
                continue;
            }
        };

        let dir_idx = batch.dir_idx;
        let dir_path = batch.dir_path;
        // 进度里的"当前路径"只在真的要推送时才转换,避免每条目录一次字符串分配
        if last_tick.elapsed() >= TICK_INTERVAL {
            cur = dir_path.to_string_lossy().into_owned();
        }

        for e in batch.entries {
            if e.is_dir {
                let Some(name) = e.name else { continue };
                // 根目录节点在 Tree::new 中已建好(idx 0),子目录按到达顺序追加,
                // 因此父索引必然小于子索引,结束时逆序聚合即可
                let idx = tree.push_node(DirNode {
                    parent: Some(dir_idx),
                    name: name.to_string_lossy().into_owned(),
                    size: 0,
                    file_count: 0,
                    children: Vec::new(),
                    denied: false,
                    deleted: false,
                });
                tree.nodes[dir_idx as usize].children.push(idx);
                dirs += 1;
                new_jobs.push((idx, dir_path.join(&name)));
                continue;
            }

            // 文件:大小、计数、扩展名、TopN 四件事一次处理完
            files += 1;
            bytes += e.size;
            {
                let node = &mut tree.nodes[dir_idx as usize];
                node.size += e.size;
                node.file_count += 1;
            }

            e.write_ext_key(&mut ext_buf);
            match exts.get_mut(ext_buf.as_str()) {
                Some(stat) => {
                    stat.0 += 1;
                    stat.1 += e.size;
                }
                None => {
                    exts.insert(ext_buf.clone(), (1, e.size));
                }
            }

            // 堆满后小于最小值的文件不可能入榜,worker 也就不会为它分配路径
            let size = e.size;
            if top.len() < TOP_N_LIMIT {
                if let Some(name) = &e.name {
                    top.push((Reverse(size), dir_idx, dir_path.join(name)));
                }
            } else if let Some(&(Reverse(min), _, _)) = top.peek() {
                if size > min {
                    if let Some(name) = &e.name {
                        top.pop();
                        top.push((Reverse(size), dir_idx, dir_path.join(name)));
                    }
                }
            }
        }

        for (idx, path) in new_jobs.drain(..) {
            walker.push_job(idx, path);
        }
        // 把「值得保留路径」的下限同步给 worker:堆满后小文件不再分配 PathBuf
        let floor = if top.len() < TOP_N_LIMIT {
            0
        } else {
            top.peek().map(|(Reverse(m), _, _)| *m).unwrap_or(0)
        };
        walker.set_top_floor(floor);

        // 统一 500ms 调度点:每 500ms 推一次进度;每 1.2s 顺便带一次部分快照。
        // 快照要克隆整棵树并序列化成 JSON,频率过高会反噬扫描速度。
        if last_tick.elapsed() >= TICK_INTERVAL {
            last_tick = Instant::now();
            emit(ScanEvent::Tick {
                dirs,
                files,
                bytes,
                cur: cur.clone(),
            });
            if last_snap.elapsed() >= snap_gap {
                last_snap = Instant::now();
                let build_start = Instant::now();
                let snapshot = build_partial(&tree, &top, &exts, &denied, files, bytes);
                // 按本次构建耗时退避,给扫描主循环和 UI 留出余量
                let cost = build_start.elapsed().saturating_mul(12);
                snap_gap = cost.clamp(SNAPSHOT_INTERVAL, MAX_SNAPSHOT_GAP);
                emit(ScanEvent::Snapshot(Box::new(snapshot)));
            }
        }
    }

    // 枚举结束:先收线程,再做最终聚合与序列化
    walker.shutdown();

    // 自底向上聚合目录大小 (父节点总是先于子节点创建,逆序即可)
    for i in (1..tree.nodes.len()).rev() {
        let (parent, size, count) = {
            let n = &tree.nodes[i];
            (n.parent, n.size, n.file_count)
        };
        if let Some(p) = parent {
            let pn = &mut tree.nodes[p as usize];
            pn.size += size;
            pn.file_count += count;
        }
    }

    let mut top_files: Vec<FileHit> = top
        .into_vec()
        .into_iter()
        .map(|(Reverse(size), dir_idx, path)| FileHit {
            path,
            size,
            dir_idx,
        })
        .collect();
    top_files.sort_unstable_by(|a, b| b.size.cmp(&a.size));

    let mut ext_stats: Vec<ExtStat> = exts
        .into_iter()
        .map(|(ext, (count, bytes))| ExtStat { ext, count, bytes })
        .collect();
    ext_stats.sort_unstable_by(|a, b| b.bytes.cmp(&a.bytes));

    emit(ScanEvent::Done(Box::new(ScanResult {
        tree,
        top_files,
        ext_stats,
        denied: denied.lock().unwrap_or_else(|p| p.into_inner()).clone(),
        total_files: files,
        total_bytes: bytes,
    })));
    Ok(())
}
