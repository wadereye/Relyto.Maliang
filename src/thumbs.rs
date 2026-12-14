use anyhow::Result;
use image::imageops::FilterType;
use rayon::prelude::*;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

/// 缩略图档位。
///
/// 取 4 档常用像素值(小 96 / 中 256 / 大 512 / 预览 1024)。
/// 四档的缓存字节合存在一张块库里(见 [`blobdb`],按 (档位, 照片 id)
/// 取块,参考 Picasa 3 的缩略图库设计);`dir_name` 只留给旧版
/// "一图一文件"缓存的迁移吸收与扫描排除规则。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    /// 小档 96px。
    Small,
    /// 中档 256px —— 默认档。
    Normal,
    /// 大档 512px。
    Big,
    /// 预览档 1024px。
    Preview,
}

impl Tier {
    /// 该档的像素边长。
    pub fn size(self) -> u32 {
        match self {
            Tier::Small => 96,
            Tier::Normal => 256,
            Tier::Big => 512,
            Tier::Preview => 1024,
        }
    }

    /// 该档的缓存子目录名。
    ///
    /// ⚠️ Small 与 Normal **不能**共用目录:两者尺寸不同(96/256),
    /// 同名文件会互相覆盖 —— 切一次小档就把中档缓存冲掉。
    /// Normal 沿用历史的 `"thumbs"` 目录以保住既有缓存。
    pub fn dir_name(self) -> &'static str {
        match self {
            Tier::Small => "smallthumbs",
            Tier::Normal => "thumbs",
            Tier::Big => "bigthumbs",
            Tier::Preview => "previews",
        }
    }

    /// 供 UI 展示的档位名。
    pub fn label(self) -> &'static str {
        match self {
            Tier::Small => crate::i18n::t("小缩略图 (96px)"),
            Tier::Normal => crate::i18n::t("普通缩略图 (256px)"),
            Tier::Big => crate::i18n::t("大缩略图 (512px)"),
            Tier::Preview => crate::i18n::t("预览图 (1024px)"),
        }
    }

    /// 该档的纹理显存占用(字节,RGBA8)。
    ///
    /// 用途:UI 提示"切到大档会多占多少显存"。
    /// 768 张 × 512×512×4 ≈ 805MB —— 这就是纹理 LRU 上限要按档位调整的原因。
    pub fn bytes(self) -> usize {
        let s = self.size() as usize;
        s * s * 4
    }

    /// 该档建议的纹理 LRU 上限(张)。
    ///
    /// 显存预算按 192MB 反推:768 张 × 256KB(256px) ≈ 192MB;
    /// 大档像素是 4 倍 → 张数降到 1/4。
    pub fn suggested_cache_cap(self) -> usize {
        const BUDGET_BYTES: usize = 192 * 1024 * 1024;
        (BUDGET_BYTES / self.bytes().max(1)).max(16)
    }

    /// 从字节值还原档位(用于跨线程传递)。
    pub fn from_u8(v: u8) -> Option<Tier> {
        match v {
            0 => Some(Tier::Small),
            1 => Some(Tier::Normal),
            2 => Some(Tier::Big),
            3 => Some(Tier::Preview),
            _ => None,
        }
    }
}

/// 全部档位(小 → 预览)。
pub const ALL_TIERS: [Tier; 4] = [Tier::Small, Tier::Normal, Tier::Big, Tier::Preview];

/// 清掉某张照片在**所有档位**的缓存块。
///
/// 索引行被删除(文件已在外部消失)后缓存块就成了无主垃圾,
/// 且 id 若被复用会显示成别的照片。监听线程删除索引时一并调用。
pub fn purge_cached(id: i64) {
    let _ = blobdb::remove_pid(id);
}

// ===================== 块存储(缩略图合并落点) =====================

/// 缩略图块库:单文件 SQLite 表,按 `(档位, 照片 id)` 存 JPEG 字节。
///
/// 参考 Picasa 3 的缩略图库设计:四档不再是散落硬盘的"一图一文件",
/// 集中成按键取块的合并库 —— 百万级缓存下,目录枚举、逐文件句柄、
/// 孤儿清理的开销全部消失;并发读写与崩溃一致性交给 SQLite(WAL)。
mod blobdb {
    use rusqlite::Connection;
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};

    /// 块库文件落点;测试进程落临时目录 —— 严禁拿真实缓存当试验场。
    pub(super) fn db_path() -> PathBuf {
        #[cfg(test)]
        {
            return std::env::temp_dir()
                .join(format!("ml-thumbblob-{}", std::process::id()))
                .join("thumbcache.db");
        }
        #[cfg(not(test))]
        crate::db::cache_dir().join("thumbcache.db")
    }

    /// 测试期串行闸:gc 用例做「快照→补行→GC」的临界区时,写入侧让路,
    /// 免得并行用例的新块恰好落进快照缝隙被误判成孤儿(生产代码零影响)。
    #[cfg(test)]
    pub(super) static GC_SER: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn init() -> Option<Mutex<Connection>> {
        let p = db_path();
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let opened = (|| -> rusqlite::Result<Connection> {
            let c = Connection::open(&p)?;
            // auto_vacuum 必须排在 WAL 前:WAL 一开就落文件头,之后改档存不进(需整库 VACUUM)。
            c.execute_batch(
                "PRAGMA auto_vacuum=INCREMENTAL;
                 PRAGMA journal_mode=WAL;
                 PRAGMA synchronous=NORMAL;",
            )?;
            let _ = c.busy_timeout(std::time::Duration::from_secs(4));
            c.execute_batch(
                "CREATE TABLE IF NOT EXISTS blobs(
                     tier INTEGER NOT NULL,
                     pid  INTEGER NOT NULL,
                     data BLOB NOT NULL,
                     PRIMARY KEY(tier, pid)) WITHOUT ROWID",
            )?;
            Ok(c)
        })();
        match opened {
            Ok(c) => Some(Mutex::new(c)),
            Err(e) => {
                crate::diag::log("thumb.blobdb-open", &e.to_string());
                None
            }
        }
    }

    static WRITER: OnceLock<Option<Mutex<Connection>>> = OnceLock::new();

    fn writer() -> Option<&'static Mutex<Connection>> {
        WRITER.get_or_init(init).as_ref()
    }

    /// 确保块库已开(建库建表);合并旧库前要先把当前落点钉死。
    pub(super) fn ensure_open() -> bool {
        writer().is_some()
    }

    fn wlock(m: &Mutex<Connection>) -> std::sync::MutexGuard<'_, Connection> {
        // 写块不该因别处的 panic 连锁瘫痪:中毒锁取回内值继续用。
        m.lock().unwrap_or_else(|e| e.into_inner())
    }

    thread_local! {
        /// 每线程一条读连接:WAL 允许读写并发,UI 取块不被补图批次锁住。
        static READER: std::cell::RefCell<Option<Connection>> =
            std::cell::RefCell::new(None);
    }

    fn with_reader<R>(f: impl FnOnce(&mut Connection) -> Option<R>) -> Option<R> {
        // 先经 writer 初始化(建表),本线程读连接才可查。
        if writer().is_none() {
            return None;
        }
        READER.with(|slot| {
            let mut g = slot.borrow_mut();
            if g.is_none() {
                *g = Connection::open(db_path()).ok().and_then(|c| {
                    let _ = c.busy_timeout(std::time::Duration::from_secs(4));
                    Some(c)
                });
            }
            g.as_mut().and_then(|c| f(c))
        })
    }

    pub(super) fn get(tier: u8, pid: i64) -> Option<Vec<u8>> {
        with_reader(|c| {
            c.query_row(
                "SELECT data FROM blobs WHERE tier=?1 AND pid=?2",
                rusqlite::params![tier as i64, pid],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .ok()
        })
    }

    pub(super) fn has(tier: u8, pid: i64) -> bool {
        with_reader(|c| {
            c.query_row(
                "SELECT 1 FROM blobs WHERE tier=?1 AND pid=?2",
                rusqlite::params![tier as i64, pid],
                |_| Ok(()),
            )
            .is_ok()
            .then_some(())
        })
        .is_some()
    }

    /// 批量写入(一批一事务);空批直接成功。
    pub(super) fn put_batch(items: &[(u8, i64, Vec<u8>)]) -> anyhow::Result<()> {
        #[cfg(test)]
        let _ser = GC_SER.lock().unwrap_or_else(|e| e.into_inner());
        if items.is_empty() {
            return Ok(());
        }
        let w = writer().ok_or_else(|| anyhow::anyhow!("缩略图块库不可用"))?;
        let mut g = wlock(w);
        let tx = g.transaction()?;
        {
            let mut st = tx.prepare_cached(
                "INSERT INTO blobs(tier,pid,data) VALUES(?1,?2,?3)
                 ON CONFLICT(tier,pid) DO UPDATE SET data=excluded.data",
            )?;
            for (t, p, d) in items {
                st.execute(rusqlite::params![*t as i64, *p, d])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn remove_pid(pid: i64) -> usize {
        let Some(w) = writer() else { return 0 };
        let g = wlock(w);
        g.execute("DELETE FROM blobs WHERE pid=?1", [pid])
            .unwrap_or(0)
    }

    pub(super) fn remove_tier(tier: u8, pid: i64) {
        if let Some(w) = writer() {
            let g = wlock(w);
            let _ = g.execute(
                "DELETE FROM blobs WHERE tier=?1 AND pid=?2",
                rusqlite::params![tier as i64, pid],
            );
        }
    }

    pub(super) fn all_pids() -> Vec<i64> {
        with_reader(|c| {
            let mut st = c
                .prepare_cached("SELECT DISTINCT pid FROM blobs")
                .ok()?;
            st.query_map([], |r| r.get::<_, i64>(0))
                .map(|it| it.filter_map(|r| r.ok()).collect())
                .ok()
        })
        .unwrap_or_default()
    }

    /// 查这批 pid 里块还在的(按档)。
    pub(super) fn existing(tier: u8, pids: &[i64]) -> std::collections::HashSet<i64> {
        let mut out = std::collections::HashSet::new();
        for chunk in pids.chunks(500) {
            let got = with_reader(|c| {
                let mut sql =
                    String::from("SELECT pid FROM blobs WHERE tier=?1 AND pid IN (");
                for k in 0..chunk.len() {
                    if k > 0 {
                        sql.push(',');
                    }
                    sql.push_str(&format!("?{}", k + 2));
                }
                sql.push(')');
                let mut st = c.prepare_cached(&sql).ok()?;
                let args: Vec<i64> = std::iter::once(tier as i64)
                    .chain(chunk.iter().copied())
                    .collect();
                st.query_map(rusqlite::params_from_iter(args.iter()), |r| {
                    r.get::<_, i64>(0)
                })
                .map(|it| it.filter_map(|r| r.ok()).collect::<Vec<_>>())
                .ok()
            });
            if let Some(g) = got {
                out.extend(g);
            }
        }
        out
    }

    pub(super) fn delete_pids(pids: &[i64]) -> usize {
        let Some(w) = writer() else { return 0 };
        let g = wlock(w);
        let mut n = 0usize;
        if let Ok(mut st) = g.prepare_cached("DELETE FROM blobs WHERE pid=?1") {
            for p in pids {
                n += st.execute([*p]).unwrap_or(0);
            }
        }
        n
    }

    /// 把另一落点的旧块库并进当前库(键冲突保留现有的)。
    /// 读不出(缺表/坏文件)报 Err,调用方保留旧文件下次再试。
    pub(super) fn merge_from(path: &std::path::Path) -> anyhow::Result<usize> {
        if !path.is_file() {
            return Ok(0);
        }
        let w = writer().ok_or_else(|| anyhow::anyhow!("缩略图块库不可用"))?;
        let g = wlock(w);
        g.execute(
            "ATTACH DATABASE ?1 AS old",
            [path.to_string_lossy().to_string()],
        )?;
        let n = g.execute(
            "INSERT OR IGNORE INTO main.blobs(tier,pid,data)
             SELECT tier,pid,data FROM old.blobs",
            [],
        );
        let _ = g.execute("DETACH DATABASE old", []);
        Ok(n?)
    }

    /// 删块后的空间回收(增量,失败无妨)。
    pub(super) fn vacuum_best_effort() {
        if let Some(w) = writer() {
            let g = wlock(w);
            let _ = g.execute_batch("PRAGMA incremental_vacuum(20000)");
        }
    }
}

/// 一次查库:这批 id 里库里还有行的。
fn alive_ids(store: &crate::db::Store, chunk: &[i64]) -> std::collections::HashSet<i64> {
    store.read(|conn| {
        let mut sql = String::from("SELECT id FROM photos WHERE id IN (");
        for k in 0..chunk.len() {
            sql.push_str(&if k == 0 {
                format!("?{}", k + 1)
            } else {
                format!(",?{}", k + 1)
            });
        }
        sql.push(')');
        let mut st = match conn.prepare(&sql) {
            Ok(s) => s,
            Err(_) => return Default::default(),
        };
        st.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
            r.get::<_, i64>(0)
        })
        .map(|it| it.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
    })
}

/// 孤儿缩略图 GC:清掉「块库里有块、库里已无对应行」的块。
///
/// 孤儿来自不走 `purge_cached` 的历史删除(旧版本清行、崩溃窗口)。
/// id 复用后孤儿会被当成新照片的缓存显示成别的图,必须清。
/// 分块查库(一次拉全表 id 会吃几百 MB),只删确认无主的。
/// 返回删除的块数。
pub fn gc_orphans(store: &crate::db::Store) -> usize {
    let pids = blobdb::all_pids();
    let mut removed = 0usize;
    for chunk in pids.chunks(500) {
        let alive = alive_ids(store, chunk);
        let dead: Vec<i64> = chunk
            .iter()
            .copied()
            .filter(|id| !alive.contains(id))
            .collect();
        removed += blobdb::delete_pids(&dead);
    }
    blobdb::vacuum_best_effort();
    removed
}

/// 旧版"一图一文件"四档缓存的一次性吸收:文件读进块库、删原件。
///
/// 幂等:块里已有同键就只删文件(块为准);读不出/超 20MB 的杂项直接清。
/// 目录搬空后顺手删目录。启动后台线程调用,返回吸收的块数。
pub fn migrate_legacy_cache(cache_root: &std::path::Path) -> usize {
    let mut moved = 0usize;
    for tier in ALL_TIERS {
        let dir = cache_root.join(tier.dir_name());
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut batch: Vec<(u8, i64, Vec<u8>)> = Vec::new();
        let mut files: Vec<std::path::PathBuf> = Vec::new();
        // 攒一批吸一批:内存峰值只有一批,写入失败也不回头(缺的块下轮回填重生)。
        let mut flush = |batch: &mut Vec<(u8, i64, Vec<u8>)>,
                         files: &mut Vec<std::path::PathBuf>| {
            if blobdb::put_batch(batch).is_ok() {
                moved += batch.len();
            }
            for f in files.drain(..) {
                let _ = std::fs::remove_file(&f);
            }
            batch.clear();
        };
        for e in entries.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(stem) = name.strip_suffix(".jpg") else {
                let _ = std::fs::remove_file(&p); // 残留 .tmp 之类一律清
                continue;
            };
            let Ok(id) = stem.parse::<i64>() else {
                continue;
            };
            if blobdb::has(tier as u8, id) {
                let _ = std::fs::remove_file(&p);
                continue;
            }
            match std::fs::read(&p) {
                Ok(b) if b.len() <= 20 * 1024 * 1024 => {
                    batch.push((tier as u8, id, b));
                    files.push(p);
                }
                _ => {
                    let _ = std::fs::remove_file(&p);
                }
            }
            if batch.len() >= 256 {
                flush(&mut batch, &mut files);
            }
        }
        if !batch.is_empty() {
            flush(&mut batch, &mut files);
        }
        let _ = std::fs::remove_dir(&dir);
    }
    moved
}

/// 数据目录/系统缓存换过落点后,把旧落点遗留的块库并进当前块库。
///
/// 合并成功才删旧库(连同 wal/shm);读不出的留着下次启动再试。
/// 启动后台线程调用(须在块库首次使用前后都安全:先钉死当前落点再比对)。
pub fn relocate_legacy_blob_dbs() -> usize {
    if !blobdb::ensure_open() {
        return 0;
    }
    let cur = blobdb::db_path();
    let cur_norm = cur.canonicalize().unwrap_or_else(|_| cur.clone());
    let mut total = 0usize;
    for root in crate::db::own_cache_dirs() {
        let p = root.join("thumbcache.db");
        if !p.is_file() {
            continue;
        }
        let p_norm = p.canonicalize().unwrap_or_else(|_| p.clone());
        if p_norm == cur_norm {
            continue;
        }
        if let Ok(n) = blobdb::merge_from(&p) {
            total += n;
            let _ = std::fs::remove_file(&p);
            let _ = std::fs::remove_file(p.with_extension("db-wal"));
            let _ = std::fs::remove_file(p.with_extension("db-shm"));
        }
    }
    total
}

/// 台账对账(块缺失侧的反向 GC):`thumb_tiers` 说「已生成」、块库里块却
/// 不在的行,摘掉台账让回填重新生成。
///
/// 块库被外部清空 / 搬走后,格子会永远停在灰色占位 —— 台账不摘,
/// 回填队列永远取不到它们。只在启动时跑一轮(带设置门控),
/// 运行中的增删都走 `purge_cached` / `clear_tier_row`,台账与块保持同步。
/// 返回摘掉的台账数。
pub fn gc_missing_tiers(store: &crate::db::Store) -> usize {
    let mut cleared = 0usize;
    let mut last_id = 0i64;
    loop {
        let chunk: Vec<(i64, u8)> = store.read(|conn| {
            let mut st = match conn.prepare(
                "SELECT photo_id, tier FROM thumb_tiers WHERE photo_id > ?1
                 ORDER BY photo_id LIMIT 20000",
            ) {
                Ok(s) => s,
                Err(_) => return Vec::new(),
            };
            st.query_map([last_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? as u8))
            })
            .map(|it| it.flatten().collect())
            .unwrap_or_default()
        });
        if chunk.is_empty() {
            break;
        }
        last_id = chunk.last().map(|(id, _)| *id).unwrap_or(last_id);
        // 按档批量反查"块还在"的 id,再回对台账行。
        let mut by_tier: std::collections::HashMap<u8, Vec<i64>> = Default::default();
        for (id, t) in &chunk {
            by_tier.entry(*t).or_default().push(*id);
        }
        let mut alive: std::collections::HashSet<(i64, u8)> = Default::default();
        for (t, ids) in &by_tier {
            for id in blobdb::existing(*t, ids) {
                alive.insert((id, *t));
            }
        }
        let dead: Vec<(i64, u8)> = chunk
            .iter()
            .filter(|k| !alive.contains(k))
            .cloned()
            .collect();
        if !dead.is_empty() {
            store.clear_tier_rows(&dead);
            cleared += dead.len();
        }
    }
    cleared
}

/// 按档位读取已落块的缩略图（不解码原图）。
pub fn load_cached_tier(tier: Tier, id: i64) -> Option<image::DynamicImage> {
    let b = blobdb::get(tier as u8, id)?;
    // 按魔数认格式解码,与生成侧同一口径。
    image::load_from_memory(&b).ok()
}

/// 带自愈的缓存读取(UI 装载路径专用):块在、解不开(损坏 / 半截)时
/// 删掉坏块并摘掉该档台账,后台回填会重新生成 —— 不然台账说「已生成」,
/// 坏块永远占着位子,格子只能显示灰色占位块。
///
/// 只有「块存在但解码失败」才算损坏:块不存在是正常未生成,直接返回。
pub fn load_tier_repair(
    store: &crate::db::Store,
    tier: Tier,
    id: i64,
) -> Option<image::DynamicImage> {
    let b = blobdb::get(tier as u8, id)?;
    match image::load_from_memory(&b) {
        Ok(img) => Some(img),
        Err(_) => {
            blobdb::remove_tier(tier as u8, id);
            store.clear_tier_row(id, tier as u8);
            None
        }
    }
}

// ===================== 解码基底与缩放(②) =====================

/// 内嵌预览够不够格当某一档的基底(按目标尺寸取图)。
///
/// 边长达到目标的一半就收:上采样只会糊,但比整图解码省一个数量级的时间;
/// 达不到一半宁可整图解码,也不要糊成马赛克。
///
/// ⚠ 旧实现是硬编码的「≥128px」,于是 160px 的 EXIF 缩略图会被拿去喂
/// 512 / 1024 档 —— 大档看着就是一团糊。这里按该档的实际尺寸判。
fn embedded_ok(w: u32, h: u32, target: u32) -> bool {
    w.max(h).saturating_mul(2) >= target
}

/// 等比缩到 `size`×`size` 以内该用的目标宽高(与 `image::resize` 同一口径)。
fn fit_dims(w: u32, h: u32, size: u32) -> (u32, u32) {
    let long = w.max(h).max(1) as f64;
    let f = (size as f64 / long).min(1.0);
    (
        ((w as f64 * f).round() as u32).max(1),
        ((h as f64 * f).round() as u32).max(1),
    )
}

/// 缩到 `size` 内(保持宽高比;小图照旧放大,与网格铺满格子的观感一致)。
///
/// 缩小比例 ≥8× 时先用 `thumbnail`(内部 Nearest,按整数倍跳采样)粗缩到
/// 2×目标再精缩一趟 —— 4000×3000 的原图直接 Triangle 到 256,每个输出
/// 像素都要在十几万个源像素上加权,粗缩能省掉绝大部分采样。
fn downscale(img: image::DynamicImage, size: u32) -> image::DynamicImage {
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 || size == 0 {
        return img;
    }
    if w.max(h) >= size.saturating_mul(8) {
        let (mw, mh) = fit_dims(w, h, size.saturating_mul(2).max(1));
        return img
            .thumbnail(mw, mh)
            .resize(size, size, FilterType::Triangle);
    }
    img.resize(size, size, FilterType::Triangle)
}

/// 缩到 `size` 内,**再**按 EXIF 方向摆正。
///
/// 顺序是刻意的:先缩后转。90°/270° 旋转是纯像素置换,
/// 「缩到 S 再转」与「转完再缩到 S」结果逐像素一致(dHash 也不变),
/// 而在 4000×3000 的原图上先转一次要多花十几倍的时间与内存。
///
/// 「orientation 6/8 时交换请求宽高」在这里是恒等变换:
/// 各档的目标框都是正方形,缩放解码也按方框取长边,交换宽高不变 ——
/// 能省的只有**顺序**这一项。
fn fit_oriented(img: image::DynamicImage, size: u32, orient: u32) -> image::DynamicImage {
    apply_exif_rotation(downscale(img, size), orient)
}

/// JPEG 快路:按 DCT 缩放(1/2、1/4、1/8)直接解出小图,参考 Picasa 3。
fn decode_jpeg_scaled(src: &Path, target: u32) -> Option<image::DynamicImage> {
    let file = std::fs::File::open(src).ok()?;
    let mut dec = jpeg_decoder::Decoder::new(std::io::BufReader::new(file));
    dec.read_info().ok()?;
    let info = dec.info()?;
    if !matches!(
        info.coding_process,
        jpeg_decoder::CodingProcess::DctSequential | jpeg_decoder::CodingProcess::DctProgressive
    ) || !matches!(
        info.pixel_format,
        jpeg_decoder::PixelFormat::RGB24 | jpeg_decoder::PixelFormat::L8
    ) {
        return None;
    }
    // 长边不到目标 2 倍不触发:缩放解码占不到便宜,维持原解码器口径。
    if (info.width.max(info.height) as u32) < target.saturating_mul(2) {
        return None;
    }
    let req = target.clamp(1, u16::MAX as u32) as u16;
    let (w, h) = dec.scale(req, req).ok()?;
    let buf = dec.decode().ok()?;
    match info.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => {
            image::RgbImage::from_raw(w as u32, h as u32, buf).map(image::DynamicImage::ImageRgb8)
        }
        _ => image::GrayImage::from_raw(w as u32, h as u32, buf)
            .map(image::DynamicImage::ImageLuma8),
    }
}

/// 解码基底 + 还需施加的 EXIF 方向(1 = 已摆正,不用再转)。
///
/// 取值顺序(快的优先,能不出全图就不出):
///
/// 1. 视频 → Shell 抽帧(`image` crate 解不了容器格式);
/// 2. JPEG 内嵌 EXIF 缩略图 —— 相机原图几乎都有,免整图解码;
/// 3. 相机 RAW → **内嵌 JPEG 预览优先**,Shell 只作最后兜底;
/// 4. PSD / PSB → 只读文件里的合成图,解不了再借系统缩略图;
/// 5. 其余格式走 `image`(按魔数分派),方向随图一起交给调用方;
///    其中常规 JPEG 先试 DCT 缩放解码(见 [`decode_jpeg_scaled`])。
///
/// 1/2 出的图都已按相机方向摆正(内嵌缩略图与 Shell 缩略图都是),返回 1;
/// RAW 内嵌预览是个例外:各家相机写预览时转不转不一致,见 [`raw_embedded_preview`]。
fn decode_base(src: &Path, target: u32) -> Result<(image::DynamicImage, u32)> {
    // 1) 视频:走系统 Shell 视频缩略提供程序(系统 DirectShow 系后端),
    //    进程内完成解码,免外部进程往返。
    if crate::video::is_video(src) {
        return decode_via_shell_sized(src, target)
            .map(|i| (i, 1))
            // Shell 拿不到帧(解码器缺失等)→ 显式失败,由上层显示占位。
            .ok_or_else(|| anyhow::anyhow!("视频抽帧失败(Shell 无解码器): {}", src.display()));
    }
    // 2) 内嵌 EXIF 缩略图。
    if let Some(t) = crate::exif::read_jpeg_embedded_thumb(src)
        .and_then(|b| image::load_from_memory(&b).ok())
        .filter(|t| embedded_ok(t.width(), t.height(), target))
    {
        return Ok((t, 1));
    }
    // 3) 相机 RAW:内嵌预览优先,Shell 兜底。
    if crate::scan::is_raw(src) {
        if let Some((img, orient)) = raw_embedded_preview(src, target) {
            return Ok((img, orient));
        }
        if let Some(t) = decode_via_shell_sized(src, target) {
            return Ok((t, 1));
        }
    }
    // 4) PSD / PSB:只读文件里已合并好的合成图,不解析图层、不写回。
    //    合成图缺失(保存时未带上兼容性数据)或色彩模式暂不支持时,
    //    Windows 上再借系统缩略图提供程序兜底;都没有就明确失败立案。
    if crate::psd_preview::is_psd_path(src) {
        if let Some(img) = crate::psd_preview::decode(src) {
            return Ok((img, 1));
        }
        if let Some(t) = decode_via_shell_sized(src, target) {
            return Ok((t, 1));
        }
        return Err(anyhow::anyhow!(
            "无可用预览(合成图缺失或色彩模式暂不支持): {}",
            src.display()
        ));
    }
    // 5) 常规格式:按**魔数**分派解码器,不是按扩展名。
    //    `image::open` 是照扩展名挑解码器的:缓存台账里 3,340 条
    //    "Illegal start bytes:8950" 就是把 PNG(0x89 'P')喂给了 JPEG 解码器 ——
    //    扩展名写着 .jpg、内容其实是 PNG / WebP 的文件到处都是(下载站、客户端
    //    缓存、批量转档都这么干),按扩展名解会把它们全判成坏图立案。
    //    口径与 `scan::image_dimensions` 一致:先猜格式再解;猜不出来才回退扩展名。
    //    JPEG 先试缩放解码(见 `decode_jpeg_scaled`),不触发再整图解。
    if let Some(img) = decode_jpeg_scaled(src, target) {
        return Ok((img, read_rotation(src)));
    }
    let img = match image::ImageReader::open(src)?
        .with_guessed_format()?
        .decode()
    {
        Ok(i) => i,
        Err(e) => image::open(src).map_err(|_| e)?,
    };
    Ok((img, read_rotation(src)))
}

/// RAW 的内嵌 JPEG 预览。
///
/// 相机在 TIFF 容器里塞了一张全尺寸 JPEG,直接取它比走 Shell 解码器快一个
/// 量级,也不依赖厂商 RAW 解码扩展装没装。返回(图, 还需施加的方向)。
///
/// 摆正判定:90° 类方向(5..=8)要求宽高互换 —— 若预览自身的宽高比与
/// IFD0 声明的**相反**,说明相机写预览时已经转过了;一致(或缺 IFD0 宽高
/// 标签)则按 Orientation 转。
fn raw_embedded_preview(src: &Path, target: u32) -> Option<(image::DynamicImage, u32)> {
    for p in crate::exif::read_tiff_previews(src, crate::exif::MAX_PREVIEW_CANDIDATES) {
        let Some(img) = image::load_from_memory(&p.bytes).ok() else {
            continue; // 漏网的无损 JPEG 之类:试下一个候选
        };
        let (w, h) = (img.width(), img.height());
        if !embedded_ok(w, h, target) {
            continue; // 太小,喂这一档会糊 → 落回 Shell / 整图解码
        }
        let orient = preview_orient(&p, w, h);
        return Some((img, orient));
    }
    None
}

/// 内嵌预览还需不需要转(判定说明见 [`raw_embedded_preview`])。
fn preview_orient(p: &crate::exif::TiffPreview, w: u32, h: u32) -> u32 {
    if !matches!(p.orient, 5..=8) || p.base_w == 0 || p.base_h == 0 {
        return p.orient; // 不涉及换向,或无从判定 → 按 EXIF 方向转
    }
    if (p.base_w > p.base_h) != (w > h) {
        1 // 宽高比已反 → 相机写预览时已经转过了
    } else {
        p.orient
    }
}

/// 预览大图的**统一取图入口**。
///
/// 返回(图, 还需施加的 EXIF 方向);方向为 1 表示已摆正。
/// 取值顺序见 [`decode_base`];四条路线全失败返回 `None`(预览窗显示"加载失败")。
pub fn load_for_preview(src: &Path, max_side: u32) -> Option<(image::DynamicImage, u32)> {
    decode_base(src, max_side).ok()
}

/// AI 用画面:按 EXIF 摆正、等比缩到 `max_side` 内,不带展示画布留白。
pub fn load_for_ai(src: &Path, max_side: u32) -> Result<image::DynamicImage> {
    let (img, orient) = decode_base(src, max_side)?;
    Ok(apply_exif_rotation(downscale(img, max_side), orient))
}

/// 生成指定档位的缩略图块并写入块库;返回 dHash。
pub fn generate_tier(tier: Tier, id: i64, src: &Path) -> Result<u64> {
    let (bytes, dhash) = render_tier(tier, src)?;
    blobdb::put_batch(&[(tier as u8, id, bytes)])?;
    Ok(dhash)
}

/// 只渲染不落块:解基底 → 缩样摆正 → letterbox → JPEG 字节。
///
/// dHash **只在中档(Normal)计算** —— 它是全图感知哈希,与显示档位无关,
/// 没必要每档重算;其余档位返回 0。
fn render_tier(tier: Tier, src: &Path) -> Result<(Vec<u8>, u64)> {
    let size = tier.size();
    let (img, orient) = decode_base(src, size)?;
    let fit = fit_oriented(img, size, orient);
    // 各档独立生成,不复用更小档的缓存 —— 免得低档糊了大档。
    let dhash = if tier == Tier::Normal {
        crate::hash::dhash_u64(&fit)
    } else {
        0
    };
    Ok((letterbox_bytes(size, &fit)?, dhash))
}

/// 等比缩样到 256x256 内,居中贴浅灰画布(letterbox)。
/// 返回 (dHash):由缩样图(letterbox 之前)计算,避免边框干扰梯度。
pub fn generate(id: i64, src: &Path) -> Result<u64> {
    generate_tier(Tier::Normal, id, src)
}

/// 编码 JPEG 字节(落块用;原子性由块库事务代管,不再需要 tmp+rename)。
fn jpeg_bytes(img: &image::DynamicImage) -> Result<Vec<u8>> {
    let mut buf = std::io::Cursor::new(Vec::new());
    img.write_to(&mut buf, image::ImageFormat::Jpeg)?;
    Ok(buf.into_inner())
}

/// JPEG 缓存没有 alpha 通道:先把透明像素合成到浅灰底,免得 GIF / PNG / PSD
/// 的透明区在缩略图里变成黑块(`to_rgb8()` 会直接丢掉 alpha)。
fn flatten_on_bg(img: &image::DynamicImage, bg: image::Rgb<u8>) -> image::RgbImage {
    let rgba = img.to_rgba8();
    let mut out = image::RgbImage::from_pixel(rgba.width(), rgba.height(), bg);
    for (x, y, px) in rgba.enumerate_pixels() {
        let a = px.0[3] as u32;
        if a == 255 {
            *out.get_pixel_mut(x, y) = image::Rgb([px.0[0], px.0[1], px.0[2]]);
        } else if a > 0 {
            let mix = |s: u8, d: u8| ((s as u32 * a + d as u32 * (255 - a)) / 255) as u8;
            *out.get_pixel_mut(x, y) = image::Rgb([
                mix(px.0[0], bg.0[0]),
                mix(px.0[1], bg.0[1]),
                mix(px.0[2], bg.0[2]),
            ]);
        }
    }
    out
}

/// 把已缩样的图居中贴到 size×size 浅灰画布并编成 JPEG(letterbox)。
fn letterbox_bytes(size: u32, fit: &image::DynamicImage) -> Result<Vec<u8>> {
    let mut canvas = image::RgbImage::from_pixel(size, size, image::Rgb([248, 248, 248]));
    let x = ((size - fit.width()) as i64) / 2;
    let y = ((size - fit.height()) as i64) / 2;
    let flat = flatten_on_bg(fit, image::Rgb([248, 248, 248]));
    image::imageops::overlay(&mut canvas, &flat, x, y);
    jpeg_bytes(&image::DynamicImage::ImageRgb8(canvas))
}

/// 用 Windows Shell 缩略图扩展解码到指定尺寸（相机 RAW 等 image crate 解不了的格式）。
///
/// 走 COM `IThumbnailProvider`,
/// 借系统已安装的相机厂商 RAW 解码器出图。Shell 未就绪时返回 None。
fn decode_via_shell_sized(src: &Path, size: u32) -> Option<image::DynamicImage> {
    let (bgra, w, h) = crate::win::shell_thumbnail(src, size)?;
    // GDI 32bpp 是 BGRA，且自下而上；转成 image crate 的 RGBA8。
    let mut buf = vec![0u8; (w * h * 4) as usize];
    for y in 0..h as usize {
        for x in 0..w as usize {
            let src_i = ((h as usize - 1 - y) * w as usize + x) * 4;
            let dst_i = (y * w as usize + x) * 4;
            buf[dst_i] = bgra[src_i + 2]; // R
            buf[dst_i + 1] = bgra[src_i + 1]; // G
            buf[dst_i + 2] = bgra[src_i]; // B
            buf[dst_i + 3] = 255; // A
        }
    }
    image::RgbaImage::from_raw(w, h, buf).map(image::DynamicImage::ImageRgba8)
}

fn read_rotation(src: &Path) -> u32 {
    crate::exif::read_orientation(src)
}

/// EXIF orientation 修正（值与 imageops::rotate90=顺时针 90 一致）。
pub fn apply_exif_rotation(img: image::DynamicImage, orient: u32) -> image::DynamicImage {
    match orient {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate270().fliph(),
        8 => img.rotate270(),
        _ => img,
    }
}

/// 一轮回填的产出:成功 id + 云占位跳过 id(调用方记会话级跳过账)。
#[derive(Default)]
pub struct BackfillOut {
    pub ok: Vec<i64>,
    pub cloud_skipped: Vec<i64>,
}

/// 批量后台生成缺失缩略图；返回成功生成的照片 id 列表，仅成功才置 thumb_ok=1。
///
/// 注意:生成过程**不持有数据库锁**(只锁一小会儿取 id/path 列表),
/// 否则解码大图会长时间阻塞 UI 的数据库访问。
pub fn backfill(store: &crate::db::Store, limit: usize) -> Result<Vec<i64>> {
    Ok(backfill_tier(store, Tier::Normal, &[], &[], limit)?.ok)
}

/// 批量生成指定档位缺失的缩略图。
///
/// 返回成功生成的 id 列表。Normal 档会顺带回写 `thumb_ok=1`、`dhash` 与
/// `rich_state=2`;其余档位只记 `thumb_tiers` 表(各档独立记账)。
///
/// `visible` 是当前可见目录清单,只影响 Normal 档的取行顺序
/// (可见优先 + 全库兜底,见 [`crate::db::Store::missing_tier`])。
pub fn backfill_tier(
    store: &crate::db::Store,
    tier: Tier,
    visible: &[String],
    skip: &[i64],
    limit: usize,
) -> Result<BackfillOut> {
    let rows = store.missing_tier(tier as u8, visible, skip, limit);
    backfill_rows(store, tier, rows)
}

/// 闲时低速补齐:优先队列排空后,把其余目录的缩略图提前做好。
///
/// 打开时缓存早已落盘、只按索引取字节,文件夹切换才快;
/// 若一律等用户切过去才补,每次进新文件夹都要现等生成。这里在空闲时
/// 一小批一小批铺过去,任何可见目录 / 新导入一出现就立刻让位。
pub fn backfill_idle(store: &crate::db::Store, skip: &[i64], limit: usize) -> Result<BackfillOut> {
    let rows = store.missing_idle(skip, limit);
    backfill_rows(store, Tier::Normal, rows)
}

/// 缩略图专用 rayon 池:线程数只给核数的四分之一,且每个线程降为
/// BelowNormal。之前用全局池 —— 全局池线程按 Normal 优先级创建,首启
/// 全盘补缩略图时把所有核吃满,UI 线程同等优先级抢不到时间片,整个
/// 程序(乃至系统)卡到补齐为止。窄池 + 低优先级后,UI 永远优先拿核,
/// 生成吞吐牺牲一点,换来「补图全程不卡界面」。
fn thumb_pool() -> &'static rayon::ThreadPool {
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let n = (crate::win::cpu_count() / 4).clamp(1, 4);
        rayon::ThreadPoolBuilder::new()
            .num_threads(n)
            .thread_name(|i| format!("maliang-thumb-{i}"))
            .start_handler(|_| {
                crate::win::set_current_thread_priority(crate::win::Priority::BelowNormal)
            })
            .build()
            .expect("缩略图线程池初始化失败")
    })
}

fn backfill_rows(
    store: &crate::db::Store,
    tier: Tier,
    rows: Vec<(i64, String)>,
) -> Result<BackfillOut> {
    if rows.is_empty() {
        return Ok(BackfillOut::default());
    }
    enum RowOut {
        Cloud(i64),
        Done(i64, u64, Vec<u8>, Option<crate::scan::Derived>),
        Fail(i64, String),
    }
    // 解码编码在窄池里跑,落块由调用方一批一事务统一做。
    let outs: Vec<RowOut> = thumb_pool().install(|| {
        rows.par_iter()
            .map(|(id, path)| {
                // 云占位:跳过并上报,由 worker 记会话级跳过账,队列得以推进。
                if crate::win::is_cloud_placeholder(Path::new(path)) {
                    return RowOut::Cloud(*id);
                }
                match render_tier(tier, Path::new(path)) {
                    Ok((bytes, h)) => {
                        let d = (tier == Tier::Normal)
                            .then(|| crate::scan::read_derived(Path::new(path)));
                        RowOut::Done(*id, h, bytes, d)
                    }
                    Err(e) => RowOut::Fail(*id, short_reason(&e)),
                }
            })
            .collect()
    });
    let alive: std::collections::HashMap<i64, String> = rows.iter().cloned().collect();
    let mut items: Vec<(u8, i64, Vec<u8>)> = Vec::new();
    let mut done: Vec<(i64, u64, Option<crate::scan::Derived>)> = Vec::new();
    let mut cloud_skipped: Vec<i64> = Vec::new();
    for o in outs {
        match o {
            RowOut::Cloud(id) => cloud_skipped.push(id),
            RowOut::Done(id, h, bytes, d) => {
                items.push((tier as u8, id, bytes));
                done.push((id, h, d));
            }
            RowOut::Fail(id, why) => {
                if let Some(p) = alive.get(&id) {
                    escalate_failure(store, id, p, &why);
                }
            }
        }
    }
    if let Err(e) = blobdb::put_batch(&items) {
        // 块库写不进是环境问题不是坏图:整批原样退回下轮重试,
        // 不记失败、不立案,免得磁盘一抖就把好图打进坏媒体台账。
        crate::diag::log("thumb.put", &e.to_string());
        return Ok(BackfillOut {
            ok: Vec::new(),
            cloud_skipped,
        });
    }
    // 删除竞态:生成期间照片可能已被移出图库,刚落块的缓存必须清掉。
    let (ok, stale): (
        Vec<(i64, u64, Option<crate::scan::Derived>)>,
        Vec<(i64, u64, Option<crate::scan::Derived>)>,
    ) = done
        .into_iter()
        .partition(|(id, _, _)| alive.get(id).is_some_and(|p| store.photo_alive(*id, p)));
    for (id, _, _) in &stale {
        purge_cached(*id);
    }
    if ok.is_empty() {
        return Ok(BackfillOut {
            ok: Vec::new(),
            cloud_skipped,
        });
    }
    if tier == Tier::Normal {
        let batch: Vec<(i64, u64, Option<&crate::scan::Derived>)> =
            ok.iter().map(|(id, h, d)| (*id, *h, d.as_ref())).collect();
        store.mark_derived(&batch)?;
    }
    for (id, _, _) in &ok {
        let _ = store.mark_tier_done(*id, tier as u8);
    }
    Ok(BackfillOut {
        ok: ok.into_iter().map(|(id, _, _)| id).collect(),
        cloud_skipped,
    })
}

/// 派生失败记账,累计到阈值就立案进坏媒体台账。
///
/// 立案后 `rich_state` 变 3、行出队,不再每轮重试同一张坏图;
/// 网格右键给「隐藏此文件 / 不隐藏」两个出口(Hide / Don't Hide 两态),
/// 后者删台账并把行放回待派生。
fn escalate_failure(store: &crate::db::Store, id: i64, path: &str, why: &str) {
    if store.mark_thumb_fail(id) < crate::db::BAD_MEDIA_THRESHOLD {
        return;
    }
    let _ = store.mark_bad_media(path, why);
}

/// 台账里存的原因串:截断到一行,免得 anyhow 的因果链把台账撑成日志。
fn short_reason(e: &anyhow::Error) -> String {
    let s = format!("{e:#}");
    let mut t: String = s.chars().take(160).collect();
    if t.len() < s.len() {
        t.push('…');
    }
    t
}

/// UI 发布的「当前可见目录」清单:worker 每轮取行前读一次。
///
/// 派生队列的排序键是**可见优先 + 全库兜底**(用户已拍):
/// 眼前的图先清晰,但后台最终会把整个作用域做完 —— 这不是「只补看得见的」。
pub type VisibleDirs = Arc<Mutex<Vec<String>>>;

/// 造一份空的可见目录句柄(UI 与 worker 各持一个 `Arc`)。
pub fn visible_dirs() -> VisibleDirs {
    Arc::new(Mutex::new(Vec::new()))
}

/// 闲时补齐每批的张数:小批短间隔,既不霸占磁盘也不至于 2 秒才动一批。
const IDLE_BATCH: usize = 8;
/// 闲时补齐两批之间的让出时间(毫秒)。
const IDLE_GAP_MS: u64 = 120;
/// 优先队列两批之间的让出时间(毫秒)。
///
/// 首启全盘补图是持续数分钟到数小时的洪峰,批与批之间若无缝衔接,
/// UI 每帧都要从满负荷的后台解码里抢时间片。批间留一条呼吸缝,
/// 一批 32 张的解码量也保证了 UI 侧「占位格逐批变清晰」的即时感。
const BATCH_GAP_MS: u64 = 25;

/// 常驻后台缩略图 worker 的对外句柄。
///
/// 持有停止信号与"完成信号"接收端。
pub struct ThumbWorker {
    handle: Option<std::thread::JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    /// 每完成一批就发一次信号,携带本批生成成功的照片 id 列表。
    /// UI 据此把对应格子的占位纹理换成真图。
    pub done: mpsc::Receiver<Vec<i64>>,
    /// 当前要补齐的档位(UI 切档 → worker 改补那一档)。
    pub tier: Arc<AtomicU8>,
    /// UI 发布的可见目录清单(可见优先 + 全库兜底)。
    /// 用 [`ThumbWorker::publish_visible`] 写,worker 每轮取行前读一次快照。
    visible: VisibleDirs,
    /// 是否有活要干(空轮后置闲;UI 据此决定要不要持续重绘)。
    pub active: Arc<AtomicBool>,
    /// 唤醒定居的 UI(发布新清单 / 落批时主动 request_repaint)。
    ctx: egui::Context,
}

/// 一次性给**误判**的坏图销案(台账 3,427 条里 3,340 条写着
/// "Illegal start bytes:8950" —— 那是 0x89 'P',PNG 的头被喂给了 JPEG 解码器)。
///
/// 判据不看台账里的原因串(那是历史文案,改一次措辞就对不上),而是**现在**拿
/// 魔数重认一次格式:认得出来 = 改成按魔数分派之后能解,该销案重排队;
/// 认不出来 = 真坏或格式不支持,留在台账里不折腾。
/// 文件已经不存在的行也不动:那是另一件事(缺失清理),不在这一刀的范围里。
///
/// 标记带版本号:解码口径再改一次就往前推一格,老台账要重新过一遍。
fn reset_misfiled_bad_media_once(store: &crate::db::Store) {
    const MARK: &str = "bad_media_resniffed";
    const VERSION: &str = "v1";
    if store.get_setting(MARK).as_deref() == Some(VERSION) {
        return;
    }
    let clear: Vec<String> = store
        .bad_media()
        .into_iter()
        .map(|b| b.path)
        .filter(|p| image::ImageFormat::from_path(Path::new(p)).is_ok())
        .collect();
    let _ = store.unmark_bad_media_batch(&clear);
    let _ = store.set_setting(MARK, VERSION);
}

/// 启动**常驻**缩略图后台线程(+ 多档 + 作用域队列)。
///
/// 行为(缩略图缓存后台生成):
/// - 补齐的是**派生门放行的行**(`rich_state=1`),不再是"所有 `thumb_ok=0`";
/// - 之后每 2 秒查一次库,发现新增/变更照片就继续补(扫描后自动补齐);
/// - 每批完成后通过 `done` 通道通知 UI,UI 据此清掉对应纹理缓存并重绘网格;
/// - **档位可变**:UI 改 `tier` 后,worker 下一轮就改补那一档
///   按需从对应档位的缓存取,缺则生成 —— 各档独立记账)。
///
/// 线程优先级降为 BelowNormal,不与 UI 抢核。
pub fn spawn_worker(
    store: Arc<crate::db::Store>,
    visible: VisibleDirs,
    ctx: egui::Context,
) -> ThumbWorker {
    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let active = Arc::new(AtomicBool::new(true));
    let active2 = active.clone();
    let tier = Arc::new(AtomicU8::new(Tier::Normal as u8));
    let tier2 = tier.clone();
    let visible2 = visible.clone();
    let ctx2 = ctx.clone();
    let handle = std::thread::spawn(move || {
        crate::win::set_current_thread_priority(crate::win::Priority::BelowNormal);
        // 误判坏图的一次性销案放在 worker 线程里做:几千个文件要各读一次头,
        // 挂在 UI 线程上会卡住第一帧。
        reset_misfiled_bad_media_once(&store);
        // 批内走专用窄池(见 `thumb_pool`),批规模取小批:一批完成 → 通知 UI
        // 一次 → 占位格立刻换真图。大批只减少通信次数,却让单批解码拖长、
        // 占住写库连接,首启全盘场景下 UI 会长时间看不到新图。
        let batch = (crate::win::cpu_count() * 4).clamp(8, 32);
        let mut last_tier = Tier::Normal;
        // 云占位会话级跳过账:5 分钟后重查一次(用户可能已钉住/下载)。
        let mut cloud_skip: std::collections::HashSet<i64> = std::collections::HashSet::new();
        let mut skip_born = std::time::Instant::now();
        // 连续「整批都是云占位」的轮数:每攒满一批就让一步,别贴着内核空转。
        let mut cloud_rounds = 0u32;
        while !stop2.load(Ordering::Relaxed) {
            let cur = tier2.load(Ordering::Relaxed);
            let t = Tier::from_u8(cur).unwrap_or(Tier::Normal);
            if t != last_tier {
                last_tier = t;
                cloud_skip.clear();
                skip_born = std::time::Instant::now();
                active2.store(true, Ordering::Relaxed);
            }
            if skip_born.elapsed() > Duration::from_secs(300) {
                cloud_skip.clear();
                skip_born = std::time::Instant::now();
                cloud_rounds = 0;
            }
            let vis: Vec<String> = visible2.lock().unwrap().clone();
            // 交互冷却:全库补漏停,用户眼前的目录照常补(批次减半)。
            let cooling = !crate::idle::idle();
            if cooling && vis.is_empty() {
                active2.store(false, Ordering::Relaxed);
                std::thread::sleep(crate::idle::backoff());
                continue;
            }
            let use_batch = if cooling { (batch / 2).max(1) } else { batch };
            let skip: Vec<i64> = cloud_skip.iter().copied().collect();
            let t_batch = std::time::Instant::now();
            let out = backfill_tier(&store, t, &vis, &skip, use_batch).unwrap_or_default();
            if crate::diag::enabled() {
                crate::diag::span(
                    "thumb.batch",
                    t_batch.elapsed().as_millis(),
                    &format!(
                        "tier={:?} got={} cloud={}",
                        t,
                        out.ok.len(),
                        out.cloud_skipped.len()
                    ),
                );
            }
            let had_cloud = !out.cloud_skipped.is_empty();
            cloud_skip.extend(out.cloud_skipped);
            let ids = out.ok;
            if !ids.is_empty() {
                cloud_rounds = 0;
                active2.store(true, Ordering::Relaxed);
                let _ = tx.send(ids);
                ctx2.request_repaint();
                std::thread::sleep(Duration::from_millis(BATCH_GAP_MS));
                continue;
            }
            if t == Tier::Normal && !cooling {
                let idle = backfill_idle(&store, &skip, IDLE_BATCH).unwrap_or_default();
                cloud_skip.extend(idle.cloud_skipped);
                if !idle.ok.is_empty() {
                    cloud_rounds = 0;
                    active2.store(true, Ordering::Relaxed);
                    let _ = tx.send(idle.ok);
                    ctx2.request_repaint();
                    std::thread::sleep(Duration::from_millis(IDLE_GAP_MS));
                    continue;
                }
            }
            // 本批全是云占位:跳过账已记,继续取下一批;但连着空转多轮就让一步,
            // 不然一批几十次「查库 → 全云占位 → 再查」会把一个核吃满。
            if had_cloud {
                cloud_rounds += 1;
                if cloud_rounds % 8 == 0 {
                    std::thread::sleep(Duration::from_millis(20));
                }
                continue;
            }
            active2.store(false, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(2000));
        }
    });
    ThumbWorker {
        handle: Some(handle),
        stop,
        done: rx,
        tier,
        visible,
        active,
        ctx,
    }
}

impl ThumbWorker {
    /// 发布当前可见目录(网格所在目录 / 搜索结果覆盖的目录)。
    ///
    /// worker 下一轮取行时就先补这些目录里的行,不足一批再用全库兜底。
    /// 清单没变就不写锁,免得逐帧调用白白抢一次互斥。
    pub fn publish_visible(&self, dirs: Vec<String>) {
        let mut g = self.visible.lock().unwrap();
        if *g != dirs {
            *g = dirs;
            // 新清单 = 有新活:置忙 + 唤醒定居的 UI。
            self.active.store(true, Ordering::Relaxed);
            self.ctx.request_repaint();
        }
    }

    /// 停止 worker(UI 退出时调用)。
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.handle.take();
    }
}

impl Drop for ThumbWorker {
    /// App 被丢弃时(退出)通知 worker 停止。
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 重新生成单张缩略图并回写 dhash/thumb_ok(烘培保存后调用)。
pub fn regen(store: &crate::db::Store, id: i64) -> Result<()> {
    let path: String = store
        .read(|conn| conn.query_row("SELECT path FROM photos WHERE id=?1", [id], |r| r.get(0)))?;
    let h = generate(id, Path::new(&path))?;
    store.write(|conn| -> anyhow::Result<()> {
        conn.execute(
            "UPDATE photos SET thumb_ok=1, dhash=?2 WHERE id=?1",
            rusqlite::params![id, h as i64],
        )?;
        Ok(())
    })?;
    Ok(())
}

// ===== 预览缓存 =====

/// 预览图的最长边(像素)。预览图是独立的缓存档。
pub const PREVIEW_SIZE: u32 = 1024;

/// 预览缓存块是否已存在(查看窗用它区分"还在生成"与"生成失败")。
pub fn has_preview(id: i64) -> bool {
    blobdb::has(Tier::Preview as u8, id)
}

/// 读取已缓存的预览图(不解码原图)。命中即返回。
pub fn load_preview_cached(id: i64) -> Option<image::DynamicImage> {
    load_cached_tier(Tier::Preview, id)
}

/// 生成预览图并写入块库(后台线程调用)。
///
/// 取图统一走 `load_for_preview`(内嵌缩略图 → RAW 内嵌预览 → Shell → 全图解码),
/// 再等比缩到 1024 内、按 EXIF 方向摆正、编成 jpeg 落块。
///
/// **不计算 dHash** —— dHash 是全图感知哈希,中档已算过,预览档复用即可。
pub fn build_preview(id: i64, src: &Path) -> Result<()> {
    let (img, orient) = load_for_preview(src, PREVIEW_SIZE)
        .ok_or_else(|| anyhow::anyhow!("预览解码失败: {}", src.display()))?;
    // 预览**不放大**:小图原样摆正即可(缩略图那一路才需要铺满格子)。
    let resized = if img.width().max(img.height()) > PREVIEW_SIZE {
        fit_oriented(img, PREVIEW_SIZE, orient)
    } else {
        apply_exif_rotation(img, orient)
    };
    blobdb::put_batch(&[(Tier::Preview as u8, id, jpeg_bytes(&resized)?)])
}

/// 预览请求的后台结果通道类型。
pub type PreviewRx = mpsc::Receiver<(i64, Result<bool, String>)>;

/// 预览 worker 的对外句柄(可停止)。
pub struct PreviewWorker {
    /// 发送预览请求 (照片 id, 路径)。
    pub req: mpsc::Sender<(i64, String)>,
    /// 接收完成信号 (照片 id, 结果)。
    pub done: PreviewRx,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

/// 启动预览生成 worker(常驻)。
///
/// UI 打开一张照片时:先看 `load_preview_cached` 有没有缓存;
/// 没有就发请求给这个 worker,worker 在后台解码 + 落盘,
/// 完成后通过通道回报,UI 再加载纹理。
///
/// 这样 UI 线程**不做解码**(同步 `image::open` 4K 原图会卡住界面几百毫秒),
/// 预览解码在后台线程完成(不阻塞 UI)。
pub fn spawn_preview_worker(store: Arc<crate::db::Store>) -> PreviewWorker {
    let (req_tx, req_rx) = mpsc::channel::<(i64, String)>();
    let (done_tx, done_rx) = mpsc::channel::<(i64, Result<bool, String>)>();
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let handle = std::thread::spawn(move || {
        crate::win::set_current_thread_priority(crate::win::Priority::BelowNormal);
        while !stop2.load(Ordering::Relaxed) {
            // 阻塞等待请求(有请求才干活,不空转)。
            let req = match req_rx.recv_timeout(Duration::from_millis(500)) {
                Ok(r) => r,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            let (id, path) = req;
            // 已有缓存 → 直接回报命中。
            if has_preview(id) {
                let _ = done_tx.send((id, Ok(true)));
                continue;
            }
            let res = build_preview(id, Path::new(&path))
                .map(|_| true)
                .map_err(|e| e.to_string());
            if res.is_ok() {
                if store.photo_alive(id, &path) {
                    let _ = store.mark_tier_done(id, Tier::Preview as u8);
                } else {
                    // 删除竞态:生成期间已被移出图库 → 丢弃刚写的缓存。
                    purge_cached(id);
                }
            }
            let _ = done_tx.send((id, res));
        }
    });
    PreviewWorker {
        req: req_tx,
        done: done_rx,
        stop,
        handle: Some(handle),
    }
}

impl PreviewWorker {
    /// 停止预览 worker(UI 退出时调用)。
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.handle.take();
    }
}

impl Drop for PreviewWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 生成测试专用的**唯一**照片 id。
    ///
    /// 缩略图块库在测试进程内是**跨线程共享**的(各用例共用同一张块库),
    /// 用固定 id 会与其它测试(或历史遗留块)撞车 ——
    /// 表现为"初始应无缓存"这类断言偶发失败。
    ///
    /// 因此 id 由「纳秒时间戳低位 + 进程内自增序号」合成:
    /// - 时间戳保证**跨运行**不重复 —— 单靠 PID 不够,系统会循环复用 PID;
    /// - 自增序号保证**同进程内**多个测试互不干扰。
    fn unique_id() -> i64 {
        use std::sync::atomic::AtomicU64;
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed) as i64;
        900_000_000 + ((nanos % 900_000) * 1_000) + seq
    }

    /// 清掉某个 id 在所有档位目录下留下的缓存文件。
    ///
    /// 缓存目录位于进程之外、不会被自动回收,测试写完必须自己清:
    /// 否则既会无限堆积(此前单目录已积累数百个历史文件),
    /// 也让「初始应无缓存」这类断言变成靠运气。
    fn purge_cache(id: i64) {
        purge_cached(id);
    }

    /// 测试期缓存清理守卫:`Drop` 时清掉该 id 的缓存文件。
    ///
    /// 用守卫而非在测试末尾手写清理,是为了**断言失败时也能清干净** ——
    /// 否则一次失败的测试留下脏文件,会反过来污染下一次运行。
    struct CacheGuard(i64);

    impl Drop for CacheGuard {
        fn drop(&mut self) {
            purge_cache(self.0);
        }
    }

    /// 回归:缓存清理必须覆盖**全部**档位(按 pid 整行删块)。
    #[test]
    fn purge_cache_clears_every_tier() {
        let id = unique_id();
        let _guard = CacheGuard(id);
        // 每个档位各落一块,模拟刚生成完缓存的状态。
        let good = jpeg_bytes(&image::DynamicImage::ImageRgb8(image::RgbImage::new(8, 8))).unwrap();
        let items: Vec<(u8, i64, Vec<u8>)> =
            ALL_TIERS.iter().map(|t| (*t as u8, id, good.clone())).collect();
        blobdb::put_batch(&items).unwrap();
        for tier in ALL_TIERS {
            assert!(blobdb::has(tier as u8, id), "{tier:?} 缓存块应已写入");
        }
        purge_cache(id);
        for tier in ALL_TIERS {
            assert!(!blobdb::has(tier as u8, id), "{tier:?} 缓存清理后不应残留");
        }
    }

    /// 块库往返:写入 → 读回 → 同键覆盖 → 单档删 / 整照删。
    #[test]
    fn blobdb_roundtrip() {
        let id = unique_id();
        let _guard = CacheGuard(id);
        assert!(blobdb::get(Tier::Normal as u8, id).is_none(), "初始应读不到");
        blobdb::put_batch(&[
            (Tier::Normal as u8, id, b"A".to_vec()),
            (Tier::Big as u8, id, b"B".to_vec()),
        ])
        .unwrap();
        assert_eq!(blobdb::get(Tier::Normal as u8, id).unwrap(), b"A");
        assert_eq!(blobdb::get(Tier::Big as u8, id).unwrap(), b"B");
        // 同键重写覆盖旧块。
        blobdb::put_batch(&[(Tier::Normal as u8, id, b"A2".to_vec())]).unwrap();
        assert_eq!(blobdb::get(Tier::Normal as u8, id).unwrap(), b"A2");
        blobdb::remove_tier(Tier::Normal as u8, id);
        assert!(blobdb::get(Tier::Normal as u8, id).is_none(), "该档块应已删");
        assert!(blobdb::get(Tier::Big as u8, id).is_some(), "别档不应受牵连");
        assert_eq!(blobdb::remove_pid(id), 1, "整照清块应报实数");
        assert!(blobdb::get(Tier::Big as u8, id).is_none());
    }

    /// 建库 pragma 必须真正落盘:增量 auto_vacuum 只有排在 WAL 前才存得进。
    #[test]
    fn blobdb_pragmas_persist() {
        assert!(blobdb::ensure_open());
        let c = rusqlite::Connection::open(blobdb::db_path()).unwrap();
        let jm: String = c.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        assert_eq!(jm.as_str(), "wal", "块库应常驻 WAL");
        let av: i64 = c.query_row("PRAGMA auto_vacuum", [], |r| r.get(0)).unwrap();
        assert_eq!(av, 2, "增量 auto_vacuum 应已落盘(否则空间还不回)\
            —— WAL 一开就锁死文件头,此 pragma 必须排在 WAL 前");
    }

    /// `existing` 只认「该档 + 该 pid」都有块的行(gc_missing_tiers 的反查口径)。
    #[test]
    fn blobdb_existing_reports_present_pids() {
        let a = unique_id();
        let b = unique_id();
        let _ga = CacheGuard(a);
        let _gb = CacheGuard(b);
        blobdb::put_batch(&[(Tier::Big as u8, a, b"x".to_vec())]).unwrap();
        let got = blobdb::existing(Tier::Big as u8, &[a, b]);
        assert!(got.contains(&a) && !got.contains(&b));
        assert!(
            blobdb::existing(Tier::Small as u8, &[a]).is_empty(),
            "换一档不算数"
        );
    }

    /// 旧版"一图一文件"目录被吸收进块库:块在、原件删、杂项清。
    #[test]
    fn migrate_legacy_cache_absorbs_files() {
        let id = unique_id();
        let _guard = CacheGuard(id);
        let root = std::env::temp_dir().join(format!("ml-legacy-{}", unique_id()));
        let good = jpeg_bytes(&image::DynamicImage::ImageRgb8(image::RgbImage::new(8, 8))).unwrap();
        let dir = root.join(Tier::Normal.dir_name());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{id}.jpg")), &good).unwrap();
        std::fs::write(dir.join("x.jpg.tmp"), b"tmp").unwrap();
        let moved = migrate_legacy_cache(&root);
        assert!(moved >= 1, "至少应吸收一枚: {moved}");
        assert_eq!(blobdb::get(Tier::Normal as u8, id).unwrap(), good);
        assert!(!dir.join(format!("{id}.jpg")).exists(), "吸收后原件应删");
        assert!(!dir.join("x.jpg.tmp").exists(), "残留杂项应清");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 旧落点块库并入当前库:缺的补进、已有的保留自己那份。
    #[test]
    fn blobdb_merge_from_keeps_existing() {
        let keep_id = unique_id();
        let new_id = unique_id();
        let _g1 = CacheGuard(keep_id);
        let _g2 = CacheGuard(new_id);
        blobdb::put_batch(&[(Tier::Normal as u8, keep_id, b"CUR".to_vec())]).unwrap();
        // 手造一份同构的"旧块库":一条同键、一条新键。
        let old_dir = std::env::temp_dir().join(format!("ml-oldblob-{}", unique_id()));
        std::fs::create_dir_all(&old_dir).unwrap();
        let old = old_dir.join("thumbcache.db");
        {
            let c = rusqlite::Connection::open(&old).unwrap();
            c.execute_batch(
                "CREATE TABLE blobs(
                     tier INTEGER NOT NULL,
                     pid  INTEGER NOT NULL,
                     data BLOB NOT NULL,
                     PRIMARY KEY(tier, pid)) WITHOUT ROWID",
            )
            .unwrap();
            c.execute(
                "INSERT INTO blobs VALUES(1,?1,?2)",
                rusqlite::params![keep_id, b"OLD".to_vec()],
            )
            .unwrap();
            c.execute(
                "INSERT INTO blobs VALUES(1,?1,?2)",
                rusqlite::params![new_id, b"NEW".to_vec()],
            )
            .unwrap();
        }
        let n = blobdb::merge_from(&old).unwrap();
        assert_eq!(n, 1, "只应并入缺的那一块,实际 {n}");
        assert_eq!(blobdb::get(Tier::Normal as u8, keep_id).unwrap(), b"CUR");
        assert_eq!(blobdb::get(Tier::Normal as u8, new_id).unwrap(), b"NEW");
        blobdb::remove_pid(new_id);
        let _ = std::fs::remove_dir_all(&old_dir);
    }

    /// 内嵌 EXIF 缩略图路径端到端(把一张真编码的 JPEG 塞进 APP1 当内嵌预览)。
    #[test]
    fn generate_uses_embedded_thumb() {
        let mut img = image::RgbImage::new(300, 200);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgb([(x % 256) as u8, (y % 256) as u8, 128]);
        }
        let mut jpg_bytes: Vec<u8> = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut jpg_bytes),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        // 手工构造 APP1/Exif,IFD1 指向该 JPEG
        let mut tiff: Vec<u8> = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        // IFD0 是空的:8(TIFF 头)+ 2(计数=0)+ 0 条目录项 + 4(next 指针)。
        let ifd1_at = 8 + 2 + 4;
        tiff.extend_from_slice(&0u16.to_le_bytes()); // IFD0 空
        tiff.extend_from_slice(&(ifd1_at as u32).to_le_bytes()); // next=IFD1
        tiff.extend_from_slice(&3u16.to_le_bytes()); // IFD1:3 条
        let entries_len = 2 + 3 * 12 + 4;
        let thumb_at = ifd1_at + entries_len;
        let push = |buf: &mut Vec<u8>, tag: u16, typ: u16, cnt: u32, v: u32| {
            buf.extend_from_slice(&tag.to_le_bytes());
            buf.extend_from_slice(&typ.to_le_bytes());
            buf.extend_from_slice(&cnt.to_le_bytes());
            buf.extend_from_slice(&v.to_le_bytes());
        };
        push(&mut tiff, 0x0103, 3, 1, 6);
        push(&mut tiff, 0x0201, 4, 1, thumb_at as u32);
        push(&mut tiff, 0x0202, 4, 1, jpg_bytes.len() as u32);
        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff.extend_from_slice(&jpg_bytes);
        let mut full: Vec<u8> = vec![0xFF, 0xD8];
        let seg_len = 2 + 6 + tiff.len();
        full.extend_from_slice(&[0xFF, 0xE1]);
        full.extend_from_slice(&(seg_len as u16).to_be_bytes());
        full.extend_from_slice(b"Exif\x00\x00");
        full.extend_from_slice(&tiff);
        full.extend_from_slice(&[0xFF, 0xD9]);

        let dir = std::env::temp_dir().join(format!("rk-thumbgen-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("cam.jpg");
        std::fs::write(&src, &full).unwrap();
        let tid = unique_id();
        let _guard = CacheGuard(tid);
        purge_cache(tid);
        let h = generate(tid, &src).expect("内嵌缩略图路径应成功");
        assert!(h != 0, "dHash 不应为 0");
        assert!(
            load_cached_tier(Tier::Normal, tid).is_some(),
            "缩略图块应已落库"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 读回落盘缩略图不走原图解码。
    /// 生成后应能读回,且尺寸为默认档的 256×256(letterbox 画布)。
    #[test]
    fn load_cached_returns_256_canvas() {
        let dir = std::env::temp_dir().join(format!("rk-thumblog-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("a.jpg");
        let mut img = image::RgbImage::new(640, 480);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgb([(x % 256) as u8, (y % 256) as u8, 64]);
        }
        let mut buf: Vec<u8> = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut buf),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        std::fs::write(&src, &buf).unwrap();

        let id = unique_id();
        let _guard = CacheGuard(id);
        purge_cache(id);
        generate(id, &src).expect("应生成缩略图");
        let cached = load_cached_tier(Tier::Normal, id).expect("应能读回落盘缩略图");
        assert_eq!(cached.width(), Tier::Normal.size());
        assert_eq!(cached.height(), Tier::Normal.size());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AI 输入必须保留原始比例,不能读带浅灰留白的展示画布。
    #[test]
    fn load_for_ai_keeps_aspect_without_letterbox() {
        let dir = std::env::temp_dir().join(format!("rk-thumbai-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("wide.jpg");
        let mut img = image::RgbImage::new(800, 400);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgb([(x % 256) as u8, (y % 256) as u8, 32]);
        }
        let mut buf: Vec<u8> = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut buf),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        std::fs::write(&src, &buf).unwrap();

        let ai = load_for_ai(&src, 512).expect("应解出 AI 输入");
        assert_eq!((ai.width(), ai.height()), (512, 256), "应等比缩放而非补成正方形");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 生成失败要记账:同一张反复失败达阈值后立案进坏媒体台账并出队。
    /// 否则一批坏文件(如回收站元数据)会让 worker 永远空转。
    #[test]
    fn backfill_marks_repeated_failures_then_ledgers_them() {
        let store = std::sync::Arc::new(crate::db::Store::open_mem().unwrap());
        let photo_id = unique_id();
        {
            let conn = store.test_conn();
            conn.execute(
                "INSERT INTO photos(id,path,parent,mtime,size,rich_state)
                 VALUES(?1,?2,'/x',0,0,1)",
                rusqlite::params![photo_id, "/nonexistent/rk-fail/bad.jpg"],
            )
            .unwrap();
        }
        // 每轮:取到这张 → 生成失败 → 记账。三轮后达阈值立案。
        for round in 1..=3 {
            let ids = backfill_tier(&store, Tier::Normal, &[], &[], 10).unwrap().ok;
            assert!(ids.is_empty(), "第 {round} 轮不应有成功产出");
        }
        let (f, rs): (i64, i64) = store
            .test_conn()
            .query_row(
                "SELECT thumb_fail, rich_state FROM photos WHERE id=?1",
                [photo_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(f, 3, "三次失败应各记一笔");
        assert_eq!(rs, crate::db::RICH_BAD as i64, "达阈值即立案为坏文件");
        assert!(
            store.is_bad_media("/nonexistent/rk-fail/bad.jpg"),
            "台账里要有这一条"
        );
        // 出队:worker 得以推进到后续照片,不再每轮重试同一张坏图。
        assert!(
            store.missing_tier(1, &[], &[], 10).is_empty(),
            "立案后应离开回填队列"
        );
    }

    /// + 后台 worker 会把**派生门放行**(`rich_state=1`)的照片补上
    /// 缩略图,回报 id,并把状态推到已派生。
    #[test]
    fn worker_backfills_missing_thumbs() {
        let dir = std::env::temp_dir().join(format!("rk-thumbworker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("a.jpg");
        let mut buf: Vec<u8> = Vec::new();
        image::DynamicImage::ImageRgb8(image::RgbImage::new(32, 24))
            .write_to(
                &mut std::io::Cursor::new(&mut buf),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        std::fs::write(&src, &buf).unwrap();

        let store = std::sync::Arc::new(crate::db::Store::open_mem().unwrap());
        // 手动插一行(thumb_ok=0 + rich_state=1),模拟"扫描已入库、派生门已放行、
        // 缩略图还没生成"。id 走 unique_id():两个各自开 in-memory 库的测试
        // 若都用自增 id 1,会同时往同一批缓存文件上写。
        let photo_id = unique_id();
        let _guard = CacheGuard(photo_id);
        {
            let conn = store.test_conn();
            conn.execute(
                "INSERT INTO photos(id,path,parent,mtime,size,rich_state) VALUES(?1,?2,?3,0,0,1)",
                rusqlite::params![photo_id, src.to_string_lossy(), dir.to_string_lossy()],
            )
            .unwrap();
        }
        let worker = spawn_worker(store.clone(), visible_dirs(), egui::Context::default());
        // 等待 worker 回报(最多 5s)
        let mut done = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while done.is_empty() && std::time::Instant::now() < deadline {
            match worker.done.recv_timeout(Duration::from_millis(200)) {
                Ok(ids) => done.extend(ids),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(!done.is_empty(), "worker 应回报生成成功的 id");
        // 库里应已置 thumb_ok=1,且派生状态推到已派生。
        let (ok, rs): (i64, i64) = store
            .test_conn()
            .query_row(
                "SELECT thumb_ok, rich_state FROM photos WHERE path=?1",
                [&src.to_string_lossy()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(ok, 1, "应回写 thumb_ok=1");
        assert_eq!(rs, crate::db::RICH_DONE as i64, "应回写 rich_state=2");

        worker.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn thumb_stop_does_not_wait_for_slow_worker() {
        let (_, done) = mpsc::channel();
        let handle = std::thread::spawn(|| std::thread::sleep(Duration::from_secs(3)));
        let stop = Arc::new(AtomicBool::new(false));
        let worker = ThumbWorker {
            handle: Some(handle),
            stop: stop.clone(),
            done,
            tier: Arc::new(AtomicU8::new(Tier::Normal as u8)),
            visible: visible_dirs(),
            active: Arc::new(AtomicBool::new(false)),
            ctx: egui::Context::default(),
        };
        let started = std::time::Instant::now();
        worker.stop();
        assert!(stop.load(Ordering::Relaxed), "关闭必须通知缩略图线程");
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "关闭不能等待当前缩略图批次"
        );
    }

    #[test]
    fn preview_stop_does_not_wait_for_slow_worker() {
        let (req, _) = mpsc::channel();
        let (_, done) = mpsc::channel();
        let handle = std::thread::spawn(|| std::thread::sleep(Duration::from_secs(3)));
        let stop = Arc::new(AtomicBool::new(false));
        let worker = PreviewWorker {
            req,
            done,
            stop: stop.clone(),
            handle: Some(handle),
        };
        let started = std::time::Instant::now();
        worker.stop();
        assert!(stop.load(Ordering::Relaxed), "关闭必须通知预览线程");
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "关闭不能等待当前预览解码"
        );
    }

    /// 未纳入作用域(`rich_state=0`)的行不进队列 —— worker 不该去打开它。
    #[test]
    fn worker_skips_rows_out_of_scope() {
        let store = std::sync::Arc::new(crate::db::Store::open_mem().unwrap());
        let photo_id = unique_id();
        let _guard = CacheGuard(photo_id);
        {
            let conn = store.test_conn();
            conn.execute(
                "INSERT INTO photos(id,path,parent,mtime,size,rich_state)
                 VALUES(?1,'/nonexistent/rk-oos/a.jpg','/nonexistent/rk-oos',0,0,0)",
                rusqlite::params![photo_id],
            )
            .unwrap();
        }
        assert!(
            backfill_tier(&store, Tier::Normal, &[], &[], 10)
                .unwrap()
                .ok
                .is_empty(),
            "作用域外的行不该被派生"
        );
        let f: i64 = store
            .test_conn()
            .query_row(
                "SELECT thumb_fail FROM photos WHERE id=?1",
                [photo_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(f, 0, "没进队列就不该记失败");
    }

    // ===== 多档缩略图 =====

    /// 损坏缓存自愈:块在但解不开 → 删块 + 摘台账;中档还要把
    /// 已派生的行退回「待派生」,回填队列才会重新生成。
    #[test]
    fn load_tier_repair_heals_corrupt_cache() {
        let store = std::sync::Arc::new(crate::db::Store::open_mem().unwrap());
        let photo_id = unique_id();
        let _guard = CacheGuard(photo_id);
        {
            let conn = store.test_conn();
            conn.execute(
                "INSERT INTO photos(id,path,parent,mtime,size,rich_state,thumb_ok)
                 VALUES(?1,'/x/a.jpg/anything.jpg','/x',0,0,2,0)",
                rusqlite::params![photo_id],
            )
            .unwrap();
        }
        // 中档坏块:塞一段不是 JPEG 的字节占位。
        blobdb::put_batch(&[(Tier::Normal as u8, photo_id, b"not a jpeg".to_vec())]).unwrap();
        assert!(
            load_tier_repair(&store, Tier::Normal, photo_id).is_none(),
            "坏块应返回 None"
        );
        assert!(!blobdb::has(Tier::Normal as u8, photo_id), "坏块应被删掉");
        // 自愈写库走异步队列,先排干再断言。
        store.flush();
        let (ok, rs): (i64, i64) = store
            .test_conn()
            .query_row(
                "SELECT thumb_ok, rich_state FROM photos WHERE id=?1",
                [photo_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(ok, 0, "中档自愈应把 thumb_ok 退回 0");
        assert_eq!(rs, crate::db::RICH_PENDING as i64, "应退回待派生");
        // 好块不被误删。
        let good = jpeg_bytes(&image::DynamicImage::ImageRgb8(image::RgbImage::new(8, 8))).unwrap();
        blobdb::put_batch(&[(Tier::Normal as u8, photo_id, good)]).unwrap();
        assert!(
            load_tier_repair(&store, Tier::Normal, photo_id).is_some(),
            "好块应正常读回"
        );
        assert!(blobdb::has(Tier::Normal as u8, photo_id), "好块不该被动");
    }

    /// 孤儿 GC:块库里有块、照片库无对应行 → 删;有行的 → 留。
    ///
    /// 块库跨测试线程共用:先落好本例的活/死块,再在串行闸内给其它
    /// 已有 pid 补占位行 —— GC 只应删掉故意留下的"死 id",
    /// 不会误伤并行用例正在用的块。
    #[test]
    fn gc_orphans_removes_only_dead_blocks() {
        let store = std::sync::Arc::new(crate::db::Store::open_mem().unwrap());
        let alive_id = unique_id();
        let dead_id = unique_id();
        let _g1 = CacheGuard(alive_id);
        let _g2 = CacheGuard(dead_id);
        let good = jpeg_bytes(&image::DynamicImage::ImageRgb8(image::RgbImage::new(8, 8))).unwrap();
        blobdb::put_batch(&[
            (Tier::Normal as u8, alive_id, good.clone()),
            (Tier::Normal as u8, dead_id, good.clone()),
            (Tier::Small as u8, dead_id, good),
        ])
        .unwrap();
        let _ser = blobdb::GC_SER.lock().unwrap_or_else(|e| e.into_inner());
        {
            let conn = store.test_conn();
            for pid in blobdb::all_pids() {
                if pid == alive_id || pid == dead_id {
                    continue;
                }
                // path 有 UNIQUE,占位路径必须逐 pid 唯一,否则后面的全被 IGNORE。
                let _ = conn.execute(
                    "INSERT OR IGNORE INTO photos(id,path,parent,mtime,size)
                     VALUES(?1,?2,'/x',0,0)",
                    rusqlite::params![pid, format!("/x/other-{pid}.jpg")],
                );
            }
            conn.execute(
                "INSERT INTO photos(id,path,parent,mtime,size) VALUES(?1,'/x/alive.jpg','/x',0,0)",
                rusqlite::params![alive_id],
            )
            .unwrap();
        }
        let removed = gc_orphans(&store);
        assert!(removed >= 2, "至少应清掉无主的两枚,实际 {removed}");
        assert!(blobdb::has(Tier::Normal as u8, alive_id), "有行的缓存不该被清");
        assert!(!blobdb::has(Tier::Normal as u8, dead_id), "无主的缓存应被清");
        assert!(!blobdb::has(Tier::Small as u8, dead_id));
    }

    /// 档位元数据:像素尺寸、目录、LRU 上限。
    #[test]
    fn tier_metadata_is_sane() {
        assert_eq!(Tier::Small.size(), 96);
        assert_eq!(Tier::Normal.size(), 256);
        assert_eq!(Tier::Big.size(), 512);
        assert_eq!(Tier::Preview.size(), 1024);
        // 大档与小档目录不同(各档分开记账)。
        assert_ne!(Tier::Big.dir_name(), Tier::Normal.dir_name());
        assert_ne!(Tier::Preview.dir_name(), Tier::Normal.dir_name());
        // 档位越大建议 LRU 越小(显存预算 192MB)。
        assert!(Tier::Big.suggested_cache_cap() < Tier::Normal.suggested_cache_cap());
        assert!(Tier::Small.suggested_cache_cap() > Tier::Normal.suggested_cache_cap());
        // 字节数 = 边长² × 4。
        assert_eq!(Tier::Normal.bytes(), 256 * 256 * 4);
        // from_u8 往返。
        for t in ALL_TIERS {
            assert_eq!(Tier::from_u8(t as u8), Some(t));
        }
        assert_eq!(Tier::from_u8(99), None);
    }

    /// 多档生成:各档落到各自目录,尺寸正确。
    #[test]
    fn generate_tier_writes_each_tier() {
        let dir = std::env::temp_dir().join(format!("rk-tiers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("a.jpg");
        let mut img = image::RgbImage::new(400, 300);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgb([(x % 256) as u8, (y % 256) as u8, 77]);
        }
        let mut buf: Vec<u8> = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut buf),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        std::fs::write(&src, &buf).unwrap();

        let id = unique_id();
        let _guard = CacheGuard(id);
        purge_cache(id);
        for tier in [Tier::Small, Tier::Normal, Tier::Big] {
            generate_tier(tier, id, &src).expect("应生成该档");
            let got = load_cached_tier(tier, id).expect("应能读回该档");
            assert_eq!(got.width(), tier.size(), "{tier:?} 宽度不符");
            assert_eq!(got.height(), tier.size(), "{tier:?} 高度不符");
        }
        // 同照各档分键存块:小档的 96 不会冲掉大档的 512。
        assert_eq!(load_cached_tier(Tier::Small, id).unwrap().width(), 96);
        assert_eq!(load_cached_tier(Tier::Big, id).unwrap().width(), 512);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 后台 worker 按档位补齐:Normal 档回写 thumb_ok,其它档写 thumb_tiers。
    #[test]
    fn backfill_tier_marks_tier_table() {
        let dir = std::env::temp_dir().join(format!("rk-tierw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("a.jpg");
        let mut buf: Vec<u8> = Vec::new();
        image::DynamicImage::ImageRgb8(image::RgbImage::new(32, 24))
            .write_to(
                &mut std::io::Cursor::new(&mut buf),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        std::fs::write(&src, &buf).unwrap();

        let store = std::sync::Arc::new(crate::db::Store::open_mem().unwrap());
        let photo_id = unique_id();
        let _guard = CacheGuard(photo_id);
        {
            let conn = store.test_conn();
            conn.execute(
                "INSERT INTO photos(id,path,parent,mtime,size) VALUES(?1,?2,?3,0,0)",
                rusqlite::params![photo_id, src.to_string_lossy(), dir.to_string_lossy()],
            )
            .unwrap();
        }

        // Big 档(2):不写 thumb_ok,只写 thumb_tiers。
        let ids = backfill_tier(&store, Tier::Big, &[], &[], 10).unwrap().ok;
        assert_eq!(ids, vec![photo_id], "应生成 Big 档");
        let ok: i64 = store
            .test_conn()
            .query_row("SELECT thumb_ok FROM photos WHERE id=?1", [photo_id], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(ok, 0, "Big 档不应改 thumb_ok(Normal 档专用)");
        assert_eq!(store.tier_count(Tier::Big as u8), 1, "应记入 thumb_tiers");

        // 再调一次 → 没有缺失的了(幂等)。
        let again = backfill_tier(&store, Tier::Big, &[], &[], 10).unwrap().ok;
        assert!(again.is_empty(), "已生成的档不应重复生成");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ===== 预览缓存 =====

    /// 预览缓存:生成后可读回,尺寸 ≤ 1024。
    #[test]
    fn preview_cache_roundtrip() {
        let dir = std::env::temp_dir().join(format!("rk-prev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("a.jpg");
        let mut img = image::RgbImage::new(800, 600);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgb([(x % 256) as u8, 128, (y % 256) as u8]);
        }
        let mut buf: Vec<u8> = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut buf),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        std::fs::write(&src, &buf).unwrap();

        // 用进程内唯一的 id,避免与其它测试的缓存文件撞车
        // (缓存目录是全局共享的 ~/.cache/Relyto/Maliang)。
        let id = unique_id();
        let _guard = CacheGuard(id);
        purge_cache(id);
        assert!(!has_preview(id), "初始应无预览块");
        assert!(load_preview_cached(id).is_none(), "初始应无缓存");
        build_preview(id, &src).expect("应生成预览");
        let got = load_preview_cached(id).expect("应能读回预览");
        assert!(got.width() <= PREVIEW_SIZE && got.height() <= PREVIEW_SIZE);
        assert!(has_preview(id), "预览块应已落库");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `build_preview` 现在统一走 `load_for_preview`,这里锁住该入口的取值约定:
    /// 常规格式 → 返回还需施加的 EXIF 方向(无 EXIF 的 PNG 是 1);
    /// 四条路线全失败 → `None`(预览窗显示"加载失败",而不是 panic)。
    #[test]
    fn load_for_preview_routes() {
        let dir = std::env::temp_dir().join(format!("rk-lfp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("a.png");
        image::RgbImage::from_pixel(300, 200, image::Rgb([10, 20, 30]))
            .save(&src)
            .unwrap();
        let (img, orient) = load_for_preview(&src, PREVIEW_SIZE).expect("常规格式应能解码");
        assert_eq!(img.width(), 300);
        // 无 EXIF 的 PNG:方向 1 = 没什么可转的,build_preview 直接落盘。
        assert_eq!(orient, 1, "无 EXIF → 方向应为 1");
        // 不存在/无法解码的文件:视频/内嵌/RAW/常规四条路线全落空 → None
        assert!(load_for_preview(&dir.join("nope.png"), PREVIEW_SIZE).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 内嵌预览的**按档尺寸门**。
    ///
    /// 旧实现是硬编码 128px,于是 160px 的 EXIF 缩略图会被拿去喂 512/1024 档,
    /// 大档看着就是一团糊 —— 这条锁住"边长要达到目标的一半"。
    #[test]
    fn embedded_preview_is_gated_by_tier_size() {
        assert!(
            embedded_ok(160, 120, Tier::Small.size()),
            "96 档:160px 够用"
        );
        assert!(
            embedded_ok(160, 120, Tier::Normal.size()),
            "256 档:160×2=320 ≥ 256"
        );
        assert!(
            !embedded_ok(160, 120, Tier::Big.size()),
            "512 档:160px 不够,得整图解码"
        );
        assert!(!embedded_ok(160, 120, Tier::Preview.size()), "1024 档同上");
        assert!(embedded_ok(1600, 1200, Tier::Preview.size()));
        // 取的是**长边**:竖幅预览同样按长边判
        assert!(embedded_ok(120, 160, Tier::Normal.size()));
        assert!(!embedded_ok(0, 0, Tier::Small.size()));
    }

    /// 先缩后转:90° 旋转是纯像素置换,「缩到 S 再转」与「转完再缩到 S」
    /// 结果一致 —— 顺序换了但缩略图不能变(否则新旧库的重复图判定会对不上)。
    #[test]
    fn fit_oriented_matches_rotate_then_resize() {
        let mut src = image::RgbImage::from_pixel(400, 300, image::Rgb([0, 0, 0]));
        // 画几条不对称的横带,旋转后能被区分出来
        for y in 0..300u32 {
            for x in 0..400u32 {
                src.put_pixel(x, y, image::Rgb([(x / 8) as u8, (y / 4) as u8, 200]));
            }
        }
        let img = image::DynamicImage::ImageRgb8(src);
        for orient in [1u32, 3, 6, 8] {
            let a = fit_oriented(img.clone(), 96, orient);
            let b = downscale(apply_exif_rotation(img.clone(), orient), 96);
            assert_eq!(a.width(), b.width(), "orient={orient} 宽应一致");
            assert_eq!(a.height(), b.height(), "orient={orient} 高应一致");
            // 重采样的定点舍入可能差一两个色阶,但绝不能是"转错了方向"那种量级。
            let (pa, pb) = (a.to_rgb8(), b.to_rgb8());
            let max_diff = pa
                .pixels()
                .zip(pb.pixels())
                .map(|(x, y)| {
                    x.0.iter()
                        .zip(y.0.iter())
                        .map(|(u, v)| (*u as i32 - *v as i32).abs())
                        .max()
                        .unwrap_or(0)
                })
                .max()
                .unwrap_or(0);
            assert!(
                max_diff <= 2,
                "orient={orient} 换顺序后像素应一致,最大差 {max_diff}"
            );
        }
        // 90° 类方向要把宽高换过来:横图 → 竖图
        let r = fit_oriented(img, 96, 6);
        assert!(r.height() > r.width(), "横图转 90° 后应变成竖图");
    }

    /// 大比例缩小走粗缩 + 精缩,尺寸口径必须与直接 resize 一致。
    #[test]
    fn downscale_keeps_aspect_and_fits_box() {
        let big = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            2400,
            1800,
            image::Rgb([9, 9, 9]),
        ));
        let got = downscale(big.clone(), 256);
        assert_eq!(
            (got.width(), got.height()),
            (256, 192),
            "4:3 应缩成 256×192"
        );
        let direct = big.resize(256, 256, FilterType::Triangle);
        assert_eq!(
            (got.width(), got.height()),
            (direct.width(), direct.height()),
            "粗缩一趟不得改变尺寸口径"
        );
        // 小图照旧放大(网格要铺满格子)
        let small = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            40,
            30,
            image::Rgb([9, 9, 9]),
        ));
        let up = downscale(small, 256);
        assert_eq!((up.width(), up.height()), (256, 192));
        assert_eq!(fit_dims(4000, 3000, 512), (512, 384));
        assert_eq!(fit_dims(0, 0, 512), (1, 1), "退化尺寸不得为 0");
    }

    /// RAW 内嵌预览的摆正判定:宽高比与 IFD0 声明相反 → 相机已经转过了。
    #[test]
    fn preview_orient_uses_aspect_to_detect_pre_rotated() {
        let mk = |orient: u32, bw: u32, bh: u32| crate::exif::TiffPreview {
            bytes: Vec::new(),
            base_w: bw,
            base_h: bh,
            orient,
        };
        // IFD0 声明横幅 + Orientation=6(要转成竖) + 预览本身已是竖幅 → 不用再转
        assert_eq!(preview_orient(&mk(6, 6000, 4000), 4000, 6000), 1);
        // 预览还是横幅 → 必须转
        assert_eq!(preview_orient(&mk(6, 6000, 4000), 6000, 4000), 6);
        // 缺 IFD0 宽高标签 → 无从判定,保守按 EXIF 方向转
        assert_eq!(preview_orient(&mk(8, 0, 0), 4000, 6000), 8);
        // 不涉及换向的方向原样透传
        assert_eq!(preview_orient(&mk(3, 6000, 4000), 6000, 4000), 3);
        assert_eq!(preview_orient(&mk(1, 6000, 4000), 6000, 4000), 1);
    }

    /// 回归:扩展名骗人时按**魔数**认格式(坏文件台账 3,427 条里
    /// 3,340 条写着 "Illegal start bytes:8950" —— 0x89 'P' 是 PNG 的头,
    /// 被喂给了 JPEG 解码器;那些文件其实好得很)。
    #[test]
    fn decode_base_sniffs_magic_bytes_not_extension() {
        let dir = std::env::temp_dir().join(format!("maliang-decode-{}", unique_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let lying = dir.join("actually-png.jpg");
        image::DynamicImage::new_rgb8(40, 30)
            .save_with_format(&lying, image::ImageFormat::Png)
            .unwrap();
        let (img, orient) = decode_base(&lying, 256).unwrap();
        assert_eq!(
            (img.width(), img.height()),
            (40, 30),
            ".jpg 壳里的 PNG 也该解出来"
        );
        assert_eq!(orient, 1, "PNG 不带 EXIF 方向");

        // 真坏的文件仍要报错:这一刀改的是「怎么认格式」,不是「认不出就放过」。
        let junk = dir.join("junk.jpg");
        std::fs::write(&junk, b"this is not an image at all").unwrap();
        assert!(decode_base(&junk, 256).is_err(), "垃圾内容必须仍然失败");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// JPEG 缩放解码:倍率取"解出来仍够目标"的最小档;不触发条件要落回原解码。
    #[test]
    fn jpeg_scaled_decode_picks_dct_step() {
        let dir = std::env::temp_dir().join(format!("maliang-jds-{}", unique_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("big.jpg");
        let mut buf = Vec::new();
        image::RgbImage::from_fn(1200, 800, |x, y| image::Rgb([(x / 4) as u8, (y / 3) as u8, 90]))
            .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Jpeg)
            .unwrap();
        std::fs::write(&src, &buf).unwrap();

        // 256 档:1/8 出 150 不够,取 1/4 → 300×200。
        let img = decode_jpeg_scaled(&src, 256).expect("大 JPEG 应走缩放解码");
        assert_eq!((img.width(), img.height()), (300, 200));
        // 96 档:1/8 出 150 已够。
        let small = decode_jpeg_scaled(&src, 96).expect("96 档应走缩放解码");
        assert_eq!((small.width(), small.height()), (150, 100));
        // 长边 1200 < 2×1024:占不到便宜,落回原解码。
        assert!(decode_jpeg_scaled(&src, 1024).is_none());
        // PNG 不是 JPEG:直接落回。
        let png = dir.join("a.png");
        image::RgbImage::from_pixel(600, 400, image::Rgb([1, 2, 3]))
            .save(&png)
            .unwrap();
        assert!(decode_jpeg_scaled(&png, 100).is_none());

        // 走完整入口:基底长边不得低于该档要求(缩放后还要精缩)。
        let (base, _) = decode_base(&src, 256).unwrap();
        assert!(base.width().max(base.height()) >= 256, "基底长边要够 256 档用");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
