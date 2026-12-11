use crate::db::{self, Store};
use crate::i18n::t;
use anyhow::Result;
use std::collections::HashMap;
use std::path::Path;

/// 时间线分组查询：按月聚合 (photo id, month bucket "YYYY-MM")。
pub struct PhotoRow {
    pub id: i64,
    pub path: String,
    pub taken: Option<String>,
    pub star: i32,
    /// 缩略图状态(0/1;预留:网格内"缩略图缺失"提示)。
    #[allow(dead_code)]
    pub thumb_ok: i32,
    /// 像素宽高(预览信息行;EXIF 缺失时为 None)。
    pub width: Option<i32>,
    pub height: Option<i32>,
    /// 相机型号(EXIF Make/Model 合并,预览信息行)。
    pub cam: String,
    /// 标题:缩略图说明/幻灯片/属性面板显示。
    pub caption: String,
    /// GPS 坐标(十进制度;无定位为 None)。
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    /// 媒体类型:0=图片,1=视频(;`video::kind`)。
    pub kind: i32,
    /// 磁盘修改时间(ms,扫描器写入):「按最近更改排序」的 SQL 键;
    /// 没有 EXIF 拍摄时间时,时间线的月份桶也取自它(`month_from_mtime`)。
    pub mtime: i64,
    /// 文件字节数:「按大小排序」的 SQL 键;属性面板展示用。
    #[allow(dead_code)]
    pub size: i64,
    /// 所在目录(`photos.parent`,组头分组键;避免每帧从 path 反推)。
    pub parent: String,
    /// 派生状态([`crate::db::RICH_*`]):网格据此区分「未纳入派生作用域」
    /// ([`crate::db::RICH_OUT`],占位而不当失败)与「读取失败」
    /// ([`crate::db::RICH_BAD`])—— 。
    pub rich_state: i32,
}

/// `photos.mtime` 的归一表达式。历史数据里这一列有 UNIX 秒与毫秒两种写法,
/// 直接比大小会让单位大的那批永远排在最前。阈值按量级区分秒 / 毫秒 / 微秒,小数值原样保留。
const MTIME_SQL: &str = "CASE WHEN p.mtime >= 100000000000000 THEN p.mtime / 1000000
                              WHEN p.mtime >= 100000000000 THEN p.mtime / 1000
                              ELSE p.mtime END";

/// 时间线排序键:有 EXIF 拍摄时间就用它,没有时用文件修改时间兜底。
///
/// 兜底值先按 `MTIME_SQL` 归一成秒,再用 SQLite 的 `localtime` 修饰转成与
/// `taken_utc` 同一种 ISO 文本(`taken_utc` 存的本就是相机当地时间,不是 UTC),
/// 两种来源因此可以直接按字典序比先后,不必混合整数与文本。
/// `'unixepoch'` 不能省:SQLite 对整数时间值默认按儒略日解释,少了它
/// 秒级时间戳会被算成 1970-2000 年,整条时间线全部错位。
/// 截图 / PNG / 视频永远没有 EXIF,不兜底整个时间线就只剩「未知时间」。
/// `mtime <= 0` 落成 NULL:那是真没有时间,不能编一个 1970 年出来。
/// Rust 侧的月份桶见 `month_from_mtime`,必须与这里同一口径。
pub fn time_key_sql() -> String {
    format!(
        "COALESCE(NULLIF(p.taken_utc,''), CASE WHEN {MTIME_SQL} > 0 \
         THEN strftime('%Y-%m-%dT%H:%M:%S', {MTIME_SQL}, 'unixepoch', 'localtime') END)"
    )
}

/// 排序方式:拍摄日期、最近更改、大小、类型、名称。
#[derive(Debug, PartialEq, Eq, Clone, Copy, Default)]
pub enum SortBy {
    /// 拍摄日期,默认新在前,没有 EXIF 时按文件修改时间。
    #[default]
    Date,
    /// 最近更改日期,新在前。
    Recent,
    /// 文件大小,大在前。
    Size,
    /// 文件类型,扩展名升序,空值排末。
    Type,
    /// 文件名,升序。
    Name,
}

/// 视图过滤(可叠加的开关:星标 / 人脸 / 视频 / 地理标记,
/// 加上搜索框文本;全默认 = 显示全部)。
#[derive(Debug, PartialEq, Eq, Clone, Default)]
pub struct Filters {
    /// 只显示加星标的照片。
    pub starred: bool,
    /// 只显示有人物头像的照片。
    pub faces: bool,
    /// 只显示视频。
    pub movies: bool,
    /// 只显示有地理标记的照片。
    pub geotagged: bool,
    /// 搜索框文本(带自动补全;空串 = 不过滤。
    /// 匹配路径 / 标题 / 标签名)。
    pub text: String,
    /// 标签色集合(空=不过滤;独立设置,不进四位开关串)。
    pub tag_colors: Vec<String>,
    /// 显示隐藏目录里的照片(默认关;不进 `as_setting`,单独设置键)。
    pub show_hidden: bool,
}

impl SortBy {
    /// 菜单顺序:日期、最近更改、大小、类型、名称。
    pub const ALL: [SortBy; 5] = [
        SortBy::Date,
        SortBy::Recent,
        SortBy::Size,
        SortBy::Type,
        SortBy::Name,
    ];

    /// 菜单文案。
    pub fn label(self) -> &'static str {
        match self {
            SortBy::Date => t("按拍摄日期"),
            SortBy::Recent => t("按最近更改日期"),
            SortBy::Size => t("按大小"),
            SortBy::Type => t("按类型"),
            SortBy::Name => t("按名称"),
        }
    }

    /// 设置项里存的 key(与 UI 文案解耦,改文案不破坏已存配置)。
    pub fn key(self) -> &'static str {
        match self {
            SortBy::Date => "date",
            SortBy::Recent => "recent",
            SortBy::Size => "size",
            SortBy::Type => "type",
            SortBy::Name => "name",
        }
    }

    pub fn from_key(s: &str) -> Option<SortBy> {
        SortBy::ALL.into_iter().find(|x| x.key() == s)
    }
}

/// 四个过滤开关的(图标, 悬停文案),索引顺序即工具栏从左到右与设置串顺序。
/// 四枚开关对应搜索框右端的那四个小图标,顺序也沿用。
/// 过滤按钮(键,悬停提示)。提示随界面语言变,不能是 const。
pub fn filter_btns() -> [(&'static str, &'static str); 4] {
    [
        ("star", t("只显示加星标的照片")),
        ("smile", t("只显示有人物头像的照片")),
        ("video", t("只显示视频")),
        ("map-pin", t("只显示有地理标记的照片")),
    ]
}

impl Filters {
    /// 是否没有任何过滤(用于状态栏与 SQL 短路)。
    pub fn is_none(&self) -> bool {
        self.text.trim().is_empty()
            && self.tag_colors.is_empty()
            && !(self.starred || self.faces || self.movies || self.geotagged)
    }

    /// 按位读开关(索引即 UI 与设置串的顺序)。
    pub fn flag(&self, i: usize) -> bool {
        match i {
            0 => self.starred,
            1 => self.faces,
            2 => self.movies,
            _ => self.geotagged,
        }
    }

    /// 按位翻转开关。
    pub fn flip(&mut self, i: usize) {
        match i {
            0 => self.starred = !self.starred,
            1 => self.faces = !self.faces,
            2 => self.movies = !self.movies,
            _ => self.geotagged = !self.geotagged,
        }
    }

    /// 设置项里存的 4 位开关串,顺序即 `FILTER_BTNS`。
    /// 搜索文本是临时输入,不落库。
    pub fn as_setting(&self) -> String {
        (0..filter_btns().len())
            .map(|i| if self.flag(i) { '1' } else { '0' })
            .collect()
    }

    /// 标签色集合的独立设置串。
    pub fn colors_as_setting(&self) -> String {
        self.tag_colors.join(",")
    }

    /// 解析标签色设置串并忽略空槽。
    pub fn colors_from_setting(s: &str) -> Vec<String> {
        s.split(',')
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(str::to_string)
            .collect()
    }

    /// 解析 `as_setting`;长度不符或含非 0/1 一律回退全关(宁可不带过滤,不炸启动)。
    pub fn from_setting(s: &str) -> Filters {
        let mut f = Filters::default();
        for i in 0..filter_btns().len() {
            if s.as_bytes().get(i) == Some(&b'1') {
                f.flip(i);
            }
        }
        f
    }
}

/// F1–F8 快捷标签槽位。
pub struct QuickTag {
    pub key: String,
    pub tag: String,
}

/// 解析快捷标签设置串,最多保留八槽并在首个空槽停止。
pub fn parse_quick_tags(s: &str) -> Vec<QuickTag> {
    s.split('|')
        .take(8)
        .map(str::trim)
        .map(|slot| slot.split_once(':'))
        .take_while(|slot| {
            slot.is_some_and(|(key, tag)| !key.trim().is_empty() && !tag.trim().is_empty())
        })
        .map(|slot| {
            let (key, tag) = slot.expect("空槽已提前终止");
            QuickTag {
                key: key.trim().into(),
                tag: tag.trim().into(),
            }
        })
        .collect()
}

/// 序列化快捷标签并省略空槽。
pub fn serialize_quick_tags(tags: &[QuickTag]) -> String {
    tags.iter()
        .take(8)
        .filter(|q| !q.key.trim().is_empty() && !q.tag.trim().is_empty())
        .map(|q| format!("{}:{}", q.key.trim(), q.tag.trim()))
        .collect::<Vec<_>>()
        .join("|")
}

/// 返回重复出现的键位,每个键只报告一次。
pub fn dup_keys(tags: &[QuickTag]) -> Vec<String> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for q in tags {
        *counts.entry(&q.key).or_default() += 1;
    }
    let mut seen = HashMap::new();
    tags.iter()
        .filter_map(|q| {
            (counts[q.key.as_str()] > 1 && seen.insert(q.key.as_str(), ()).is_none())
                .then(|| q.key.clone())
        })
        .collect()
}

/// 相机型号池名(与 `scan.rs` / `db.rs` 的 intern 调用保持一致)。
pub const CAM_POOL: &str = "photos_cam";

/// `load_query` 里第一个用户参数的序号。
///
/// `?1` 已被相机池名占掉,用户参数从 2 起。隐藏目录的子树名单要绑参数,
/// 后面文本与标签色的占位符全跟着它挪 —— 写死序号会让整条语句
/// 在参数个数不符时报错。
const PARAM_BASE: usize = 2;

/// 全库默认加载(无过滤、按拍摄日期)。
/// app 侧一律走 `load_query`(视图带排序与过滤),这里只留给测试与历史调用点。
#[allow(dead_code)]
pub fn load_all(store: &Store) -> Result<Vec<PhotoRow>> {
    load_query(store, SortBy::Date, false, &Filters::default(), &[])
}

/// 生成标签色筛选子句,占位符从指定序号开始。
pub fn tag_color_clause(first: usize, count: usize) -> String {
    let placeholders = (0..count)
        .map(|i| format!("?{}", first + i))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "EXISTS (SELECT 1 FROM photo_tags pt JOIN tags t ON t.id=pt.tag_id
         WHERE pt.photo_id=p.id AND t.color IN ({placeholders}))"
    )
}

/// 视图过滤谓词与按序参数(池名之外的部分),供取行与月份索引共用。
/// `at` 由调用方给定起点并原地推进:`?N` 是**序号**不是个数,
/// 跳过一个号会让后面所有参数错位,取行兜底是交空手(静默变空)。
fn query_filter(
    store: &Store,
    filters: &Filters,
    at: &mut usize,
) -> (Vec<String>, Vec<String>) {
    let mut next = || {
        let a = *at;
        *at += 1;
        a
    };
    let mut where_sql: Vec<String> = Vec::new();
    let mut args: Vec<String> = Vec::new();
    if filters.starred {
        where_sql.push("p.star > 0".into());
    }
    if filters.faces {
        where_sql.push(
            "EXISTS (SELECT 1 FROM faces f WHERE f.photo_id = p.id AND f.ignored = 0)".into(),
        );
    }
    if filters.movies {
        where_sql.push("p.kind = 1".into());
    }
    if filters.geotagged {
        where_sql.push("p.lat IS NOT NULL AND p.lon IS NOT NULL".into());
    }
    // 隐藏目录是「少显示」而非过滤开关,不进 as_setting/is_none。
    // 子树那一档要绑名单,占一个号。
    let hidden_prefixes: Vec<String> = if filters.show_hidden {
        Vec::new()
    } else {
        let (clause, prefixes) = store.hidden_clause();
        if prefixes.is_empty() {
            where_sql.push(clause);
            Vec::new()
        } else {
            let a = next();
            where_sql.push(clause.replace('?', &format!("?{a}")));
            prefixes
        }
    };
    let text = filters.text.trim();
    let has_text = !text.is_empty();
    if has_text {
        let a = next();
        where_sql.push(format!(
            "(p.path LIKE ?{a} ESCAPE '\\' OR COALESCE(p.caption,'') LIKE ?{a} ESCAPE '\\'
              OR EXISTS (SELECT 1 FROM photo_tags pt JOIN tags t ON t.id = pt.tag_id
                         WHERE pt.photo_id = p.id AND t.name LIKE ?{a} ESCAPE '\\'))"
        ));
    }
    if !filters.tag_colors.is_empty() {
        let first = next();
        where_sql.push(tag_color_clause(first, filters.tag_colors.len()));
    }
    if !hidden_prefixes.is_empty() {
        args.push(db::str_json(&hidden_prefixes));
    }
    if has_text {
        args.push(format!("%{}%", like_escape(text)));
    }
    for color in &filters.tag_colors {
        args.push(color.clone());
    }
    (where_sql, args)
}

/// 带排序与过滤的加载。
///
/// 过滤走 SQL 谓词(不是取回全表再在 UI 层筛):星标/视频/地理标记是
/// `photos` 上的列,「只显示人物头像」需要 `faces` 表的 EXISTS,
/// 大图库下这一步留在 SQL 侧才不必每帧搬全表。
/// 排序键全部取自表列,SQL 拼串只用固定字面量(不接受外部输入)。
///
/// `month_keys`:非空时只装这些月份键的行(时间线分块加载用,
/// 见 `App::lazy_months`)。月份口径与 [`by_month`] 一致:有 EXIF
/// 拍摄时间取前 7 位,否则取文件时间的月份;两者都没有的行不受此限。
pub fn load_query(
    store: &Store,
    sort: SortBy,
    reverse: bool,
    filters: &Filters,
    month_keys: &[String],
) -> Result<Vec<PhotoRow>> {
    // 1 号给相机池名,过滤谓词从 2 号起发号;月份名单取下一个空位。
    let mut param_at = PARAM_BASE;
    let (mut where_sql, mut args) = query_filter(store, filters, &mut param_at);
    // 月份分块:只装已加载月份的行。月份口径与 `by_month` 一致 ——
    // 有 EXIF 拍摄时间取前 7 位,否则取文件时间的月份(归一到秒再按
    // 本地时区);名单里含空串时把「两种时间都没有」的行也放进来
    // (空串只匹配未知时间的行,不匹配有时间的行)。
    // 名单走 json_each 绑定,与隐藏子树同一套路。
    if !month_keys.is_empty() {
        let at = param_at;
        where_sql.push(format!(
            "(EXISTS (SELECT 1 FROM json_each(?{at}) AS g WHERE
                       (g.value = '' AND COALESCE(p.taken_utc,'') = '' AND {MTIME_SQL} <= 0)
                       OR (g.value <> '' AND p.taken_utc IS NOT NULL AND p.taken_utc <> ''
                           AND substr(p.taken_utc,1,7) = g.value)
                       OR (g.value <> '' AND COALESCE(p.taken_utc,'') = '' AND {MTIME_SQL} > 0
                           AND strftime('%Y-%m', {MTIME_SQL}, 'unixepoch', 'localtime') = g.value)))"
        ));
    }
    // 各模式的"自然方向"(反向开关再翻转):日期/更改新在前、大小大在前、名称升序。
    // 日期走 `time_key_sql`:没有 EXIF 的照片按文件时间落在自己该在的那个月,
    // 只有两种时间都没有的(键为 NULL)恒排最后。
    let tk = time_key_sql();
    let order = match sort {
        SortBy::Date => format!("({tk} IS NULL), {tk} DESC"),
        SortBy::Recent => format!("{MTIME_SQL} DESC"),
        SortBy::Size => "p.size DESC".to_string(),
        SortBy::Type => "(p.ext IS NULL OR p.ext = ''), COALESCE(p.ext, '') COLLATE NOCASE ASC, p.path COLLATE NOCASE ASC".to_string(),
        SortBy::Name => "p.path COLLATE NOCASE ASC".to_string(),
    };
    let order = if reverse {
        match sort {
            SortBy::Date => format!("({tk} IS NULL), {tk} ASC"),
            SortBy::Recent => format!("{MTIME_SQL} ASC"),
            SortBy::Size => "p.size ASC".to_string(),
            SortBy::Type => "(p.ext IS NOT NULL AND p.ext <> ''), COALESCE(p.ext, '') COLLATE NOCASE DESC, p.path COLLATE NOCASE DESC".to_string(),
            SortBy::Name => "p.path COLLATE NOCASE DESC".to_string(),
        }
    } else {
        order
    };
    // 派生状态只是后台排队进度,不参与排序:状态 0 的照片一样能读缓存、
    // 一样要按当前排序出现在它该在的位置。只有硬排除目录不进库,那才是真排除。
    let sql = format!(
        "SELECT p.id, p.path, p.taken_utc, p.star, p.thumb_ok, p.width, p.height,
                COALESCE(sp.value, p.cam, ''), p.lat, p.lon, p.kind, p.caption,
                p.mtime, p.size, p.parent, p.rich_state
         FROM photos p
         LEFT JOIN string_pool sp ON sp.pool = ?1 AND sp.value_id = p.cam_id
         {}
         ORDER BY {}",
        if where_sql.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", where_sql.join(" AND "))
        },
        order
    );
    // 相机型号走字符串池 —— 行里只存 `cam_id`(INTEGER),
    // 字符串本体在 `string_pool` 里去重存一份(池化列)。
    // LEFT JOIN 保证:未池化的历史行(cam 有值、cam_id 为 NULL)仍能显示。
    // 参数顺序:池名(1) → 过滤谓词的名单/文本/标签色(2 起) → 月份名单(末位)。
    args.insert(0, CAM_POOL.to_string());
    if !month_keys.is_empty() {
        args.push(db::str_json(month_keys));
    }
    let params: Vec<&dyn rusqlite::types::ToSql> = args.iter().map(|s| s as &dyn rusqlite::types::ToSql).collect();
    let rows: Vec<PhotoRow> =
        store.read(|conn| -> Result<Vec<PhotoRow>> { rows_from_sql(conn, &sql, &params) })?;
    Ok(rows)
}

/// 把固定 16 列的结果集拾成行(取数 SQL 各入口共用)。
fn rows_from_sql(
    conn: &rusqlite::Connection,
    sql: &str,
    params: &[&dyn rusqlite::types::ToSql],
) -> Result<Vec<PhotoRow>> {
    let mut st = conn.prepare(sql)?;
    let rows = st
        .query_map(rusqlite::params_from_iter(params.iter()), |r| {
            Ok(PhotoRow {
                id: r.get(0)?,
                path: r.get(1)?,
                taken: r.get(2)?,
                star: r.get(3)?,
                thumb_ok: r.get(4)?,
                width: r.get(5)?,
                height: r.get(6)?,
                // 池命中 → sp.value;未命中 → 回退旧 cam 列;都没有 → 空串
                cam: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
                lat: r.get(8)?,
                lon: r.get(9)?,
                kind: r.get(10)?,
                caption: r.get::<_, Option<String>>(11)?.unwrap_or_default(),
                mtime: r.get(12)?,
                size: r.get(13)?,
                parent: r.get(14)?,
                rich_state: r.get(15)?,
            })
        })?
        .filter_map(|r| r.ok())
        .collect();
    Ok(rows)
}

/// 按 id 集合取行(视图自带成员清单时用:重复组、相簿成员)。
///
/// 只取给定的 id,不扫全表 —— 大图库下这三个视图的成员通常只占
/// 极小一部分,整库取行(十几万行)纯属浪费。
/// 顺序按传入的 id 顺序返回,调用方要的排序自己掌握。
pub fn load_rows_by_ids(store: &Store, ids: &[i64]) -> Result<Vec<PhotoRow>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    // id 多了 SQL 的变参上限会顶到(999 个);分批取,批间保持传入顺序。
    let mut out = Vec::with_capacity(ids.len());
    for chunk in ids.chunks(500) {
        let sql = format!(
            "SELECT p.id, p.path, p.taken_utc, p.star, p.thumb_ok, p.width, p.height,
                    COALESCE(sp.value, p.cam, ''), p.lat, p.lon, p.kind, p.caption,
                    p.mtime, p.size, p.parent, p.rich_state
             FROM photos p
             LEFT JOIN string_pool sp ON sp.pool = ?1 AND sp.value_id = p.cam_id
             WHERE p.id IN ({})",
            chunk
                .iter()
                .enumerate()
                .map(|(i, _)| format!("?{}", i + 2))
                .collect::<Vec<_>>()
                .join(",")
        );
        let mut args: Vec<&dyn rusqlite::types::ToSql> = vec![&CAM_POOL];
        for id in chunk {
            args.push(id);
        }
        let rows: Vec<PhotoRow> =
            store.read(|conn| -> Result<Vec<PhotoRow>> { rows_from_sql(conn, &sql, &args) })?;
        out.extend(rows);
    }
    // 分批打乱了整体顺序:按传入的 id 顺序排回去。
    let want: std::collections::HashMap<i64, usize> =
        ids.iter().enumerate().map(|(i, &id)| (id, i)).collect();
    out.sort_by_key(|r| want.get(&r.id).copied().unwrap_or(usize::MAX));
    Ok(out)
}

/// 目录清单(每个目录的代表照片 id 与张数),供文件夹树的目录骨架独立取数。
///
/// 只出目录与统计,不取整行 —— 目录树要的是「有哪些目录」,
/// 不是「每个目录里的每张照片」。张数供组头显示。
pub fn folder_index(store: &Store) -> Vec<(String, i64, usize)> {
    store
        .read(|conn| -> Result<Vec<(String, i64, usize)>> {
            let mut st = conn.prepare(
                "SELECT parent, MIN(id), COUNT(*) FROM photos GROUP BY parent ORDER BY parent",
            )?;
            let rows: Vec<(String, i64, usize)> = st
                .query_map([], |r| {
                    let n: i64 = r.get(2)?;
                    Ok((r.get(0)?, r.get(1)?, n as usize))
                })?
                .filter_map(|r| r.ok())
                .collect();
            Ok(rows)
        })
        .unwrap_or_default()
}

/// 取某个目录(不含子孙)内的行(平铺文件夹按目录分块时用)。
///
/// `photos.parent` 上有覆盖索引,按目录取是索引点查;不按路径前缀扫,
/// 是为了不去匹配整棵子树。平铺视图的目录分组用的也是 `parent` 口径,
/// 两边一致。
pub fn load_parent_rows(
    store: &Store,
    dir: &str,
    sort: SortBy,
    reverse: bool,
    filters: &Filters,
) -> Result<Vec<PhotoRow>> {
    let mut param_at = PARAM_BASE;
    let (mut where_sql, mut args) = query_filter(store, filters, &mut param_at);
    let at = param_at;
    where_sql.push(format!("p.parent = ?{at}"));
    args.push(dir.to_string());
    let tk = time_key_sql();
    let order = match (sort, reverse) {
        (SortBy::Date, false) => format!("({tk} IS NULL), {tk} DESC"),
        (SortBy::Date, true) => format!("({tk} IS NULL), {tk} ASC"),
        (SortBy::Recent, false) => format!("{MTIME_SQL} DESC"),
        (SortBy::Recent, true) => format!("{MTIME_SQL} ASC"),
        (SortBy::Size, false) => "p.size DESC".to_string(),
        (SortBy::Size, true) => "p.size ASC".to_string(),
        (SortBy::Type, false) => {
            "(p.ext IS NULL OR p.ext = ''), COALESCE(p.ext, '') COLLATE NOCASE ASC, p.path COLLATE NOCASE ASC".to_string()
        }
        (SortBy::Type, true) => {
            "(p.ext IS NOT NULL AND p.ext <> ''), COALESCE(p.ext, '') COLLATE NOCASE DESC, p.path COLLATE NOCASE DESC".to_string()
        }
        (SortBy::Name, false) => "p.path COLLATE NOCASE ASC".to_string(),
        (SortBy::Name, true) => "p.path COLLATE NOCASE DESC".to_string(),
    };
    let sql = format!(
        "SELECT p.id, p.path, p.taken_utc, p.star, p.thumb_ok, p.width, p.height,
                COALESCE(sp.value, p.cam, ''), p.lat, p.lon, p.kind, p.caption,
                p.mtime, p.size, p.parent, p.rich_state
         FROM photos p
         LEFT JOIN string_pool sp ON sp.pool = ?1 AND sp.value_id = p.cam_id
         WHERE {}
         ORDER BY {}",
        where_sql.join(" AND "),
        order
    );
    args.insert(0, CAM_POOL.to_string());
    let params: Vec<&dyn rusqlite::types::ToSql> =
        args.iter().map(|s| s as &dyn rusqlite::types::ToSql).collect();
    store.read(|conn| -> Result<Vec<PhotoRow>> { rows_from_sql(conn, &sql, &params) })
}

/// 取某个目录子树内的行(文件夹视图选中某目录时用)。
///
/// 子树口径 = 该目录本身 + 所有子孙目录,与 `db::dir_like` 一致。
/// 匹配列是 `photos.parent`(等于 path 的父目录),不是 path:
/// parent 上有覆盖索引,平铺视图的目录分组也用同一列,两边口径一致。
/// 目录名里的 `%` `_` `\` 必须转义,否则会被当成通配符。
pub fn load_dir_rows(
    store: &Store,
    dir: &str,
    sort: SortBy,
    reverse: bool,
    filters: &Filters,
) -> Result<Vec<PhotoRow>> {
    let mut param_at = PARAM_BASE;
    let (mut where_sql, mut args) = query_filter(store, filters, &mut param_at);
    let d = dir.trim_end_matches(['\\', '/']);
    if d.is_empty() {
        // 空目录 = 整个图库,交给普通取数(不拼路径前缀)。
        return load_query(store, sort, reverse, filters, &[]);
    }
    // 子树口径复用 `db::dir_like`:直属该目录 + 该目录子树两条 LIKE 模式,
    // 与扫描对账、优先目录排序用的是同一套转义与分隔符规则。
    // 不自己拼 `=`:SQLite 的 ESCAPE 只跟在 LIKE 后面,写 `= ? ESCAPE` 是语法错;
    // 而且 `=` 大小写敏感,路径大小写不一致时会一条都匹配不到。
    let (eq_pat, sub_pat) = db::dir_like(dir);
    let at_eq = param_at;
    let at_sub = param_at + 1;
    where_sql.push(format!(
        "(p.parent LIKE ?{at_eq} ESCAPE '\\' OR p.parent LIKE ?{at_sub} ESCAPE '\\')"
    ));
    args.push(eq_pat);
    args.push(sub_pat);
    let tk = time_key_sql();
    let order = match (sort, reverse) {
        (SortBy::Date, false) => format!("({tk} IS NULL), {tk} DESC"),
        (SortBy::Date, true) => format!("({tk} IS NULL), {tk} ASC"),
        (SortBy::Recent, false) => format!("{MTIME_SQL} DESC"),
        (SortBy::Recent, true) => format!("{MTIME_SQL} ASC"),
        (SortBy::Size, false) => "p.size DESC".to_string(),
        (SortBy::Size, true) => "p.size ASC".to_string(),
        (SortBy::Type, false) => {
            "(p.ext IS NULL OR p.ext = ''), COALESCE(p.ext, '') COLLATE NOCASE ASC, p.path COLLATE NOCASE ASC".to_string()
        }
        (SortBy::Type, true) => {
            "(p.ext IS NOT NULL AND p.ext <> ''), COALESCE(p.ext, '') COLLATE NOCASE DESC, p.path COLLATE NOCASE DESC".to_string()
        }
        (SortBy::Name, false) => "p.path COLLATE NOCASE ASC".to_string(),
        (SortBy::Name, true) => "p.path COLLATE NOCASE DESC".to_string(),
    };
    let sql = format!(
        "SELECT p.id, p.path, p.taken_utc, p.star, p.thumb_ok, p.width, p.height,
                COALESCE(sp.value, p.cam, ''), p.lat, p.lon, p.kind, p.caption,
                p.mtime, p.size, p.parent, p.rich_state
         FROM photos p
         LEFT JOIN string_pool sp ON sp.pool = ?1 AND sp.value_id = p.cam_id
         WHERE {}
         ORDER BY {}",
        where_sql.join(" AND "),
        order
    );
    args.insert(0, CAM_POOL.to_string());
    let params: Vec<&dyn rusqlite::types::ToSql> =
        args.iter().map(|s| s as &dyn rusqlite::types::ToSql).collect();
    store.read(|conn| -> Result<Vec<PhotoRow>> { rows_from_sql(conn, &sql, &params) })
}

/// 首页「最近更新」的成员 id:数量有上限的虚拟相册,而不是把全库按时间
/// 铺一遍(与星标、已发邮件同族,成员随扫描
/// 增量维护,启动直接读已落盘的缩略图库)。
///
/// 三条入组门槛,全部是 SQL 谓词(每帧取行不在 Rust 侧逐行判目录):
/// 1. **该档缩略图已经落盘**(`thumb_ok=1`) —— 磁盘上还没图的一律不进
///    相册,首屏因此不会出现「等派生」的灰格子。派生状态不设门槛:
///    有缓存就该显示,跟它在不在批量派生计划里无关。
/// 2. **落在已登记的监听根内**(避免把开发资源、临时夹具等
///    一起收进库)。全盘索引会把构建产物、开发资源图标、临时夹具一起收进库,
///    它们的 mtime 永远最新,不圈范围就会把首页铺满非素材。
///    `roots` 为空表示用户还没登记任何目录,此时退回不限范围。
/// 3. **不在用户明确不要的子树里** —— 隐藏目录与移出过的目录,监听根
///    罩得住也排掉。两份名单各绑一个参数,口径同 `load_query`。
///
/// 排序键与「按最近更改」共用同一份 mtime 归一表达式。
pub fn load_recent(store: &Store, roots: &[String], limit: usize) -> Result<Vec<i64>> {
    let (where_sql, params) = recent_filter(store, roots, 1);
    let sql = format!(
        "SELECT p.id FROM photos p
         WHERE {}
         ORDER BY {MTIME_SQL} DESC, p.id DESC
         LIMIT {limit}",
        where_sql.join(" AND ")
    );
    store.read(|conn| -> Result<Vec<i64>> {
        let mut st = conn.prepare(&sql)?;
        let mut ids = Vec::with_capacity(limit);
        let mut it =
            st.query_map(rusqlite::params_from_iter(params.iter()), |r| r.get::<_, i64>(0))?;
        while let Some(row) = it.next() {
            ids.push(row?);
        }
        Ok(ids)
    })
}

/// 首页成员的共同谓词与绑定参数,序号从 start 起发。
fn recent_filter(store: &Store, roots: &[String], start: usize) -> (Vec<String>, Vec<String>) {
    let mut param_at = start;
    let mut next_param = || {
        let at = param_at;
        param_at += 1;
        at
    };
    let mut params: Vec<String> = Vec::new();
    let (hidden, hidden_prefixes) = store.hidden_clause();
    let mut where_sql = vec!["p.thumb_ok = 1".to_string(), hidden];
    if !hidden_prefixes.is_empty() {
        let at = next_param();
        params.push(db::str_json(&hidden_prefixes));
        where_sql.push(format!(
            "NOT EXISTS (SELECT 1 FROM json_each(?{at}) AS g WHERE p.parent LIKE g.value ESCAPE '\\')"
        ));
    }
    if !roots.is_empty() {
        let ors: Vec<String> = roots
            .iter()
            .filter(|d| !d.trim().is_empty())
            .map(|d| {
                let (eq, sub) = db::dir_like(d);
                let eq_at = next_param();
                let sub_at = next_param();
                params.push(eq);
                params.push(sub);
                format!("(p.parent LIKE ?{eq_at} ESCAPE '\\' OR p.parent LIKE ?{sub_at} ESCAPE '\\')")
            })
            .collect();
        if !ors.is_empty() {
            where_sql.push(format!("({})", ors.join(" OR ")));
        }
    }
    let never = store.never_prefixes();
    if !never.is_empty() {
        let at = next_param();
        params.push(db::str_json(&never));
        where_sql.push(format!(
            "NOT EXISTS (SELECT 1 FROM json_each(?{at}) AS g WHERE p.parent LIKE g.value ESCAPE '\\')"
        ));
    }
    (where_sql, params)
}

/// 首页轻量行集:SQL 侧限流,只构造要显示的若干行(与 `load_recent` 同口径)。
pub fn load_recent_rows(store: &Store, roots: &[String], limit: usize) -> Result<Vec<PhotoRow>> {
    let (where_sql, mut args) = recent_filter(store, roots, 2);
    // ?1 留给相机池名,故谓词从 ?2 起发号。
    args.insert(0, CAM_POOL.to_string());
    let sql = format!(
        "SELECT p.id, p.path, p.taken_utc, p.star, p.thumb_ok, p.width, p.height,
                COALESCE(sp.value, p.cam, ''), p.lat, p.lon, p.kind, p.caption,
                p.mtime, p.size, p.parent, p.rich_state
         FROM photos p
         LEFT JOIN string_pool sp ON sp.pool = ?1 AND sp.value_id = p.cam_id
         WHERE {}
         ORDER BY {MTIME_SQL} DESC, p.id DESC
         LIMIT {limit}",
        where_sql.join(" AND ")
    );
    let params: Vec<&dyn rusqlite::types::ToSql> = args.iter().map(|s| s as &dyn rusqlite::types::ToSql).collect();
    let rows: Vec<PhotoRow> =
        store.read(|conn| -> Result<Vec<PhotoRow>> { rows_from_sql(conn, &sql, &params) })?;
    Ok(rows)
}

/// 按目录分组,组内与组间都保持传入顺序(即排序方式直接决定组头排列)。
/// 返回 (目录, 该目录的行下标);目录名取 `PhotoRow::parent`。
pub fn by_folder(rows: &[PhotoRow]) -> Vec<(String, Vec<usize>)> {
    let mut order: Vec<String> = Vec::new();
    let mut buckets: HashMap<String, Vec<usize>> = Default::default();
    for (i, r) in rows.iter().enumerate() {
        let key = if r.parent.is_empty() {
            match folder_of(&r.path) {
                Some(p) => p.to_string(),
                None => String::new(),
            }
        } else {
            r.parent.clone()
        };
        if !buckets.contains_key(&key) {
            order.push(key.clone());
        }
        buckets.entry(key).or_default().push(i);
    }
    order
        .into_iter()
        .map(|k| {
            let idx = buckets.remove(&k).unwrap_or_default();
            (k, idx)
        })
        .collect()
}

/// 取路径的父目录(空路径/根返回 None)。
fn folder_of(path: &str) -> Option<&str> {
    let p = Path::new(path);
    p.parent().and_then(|x| x.to_str()).map(|s| s.trim_end())
}

/// 组的显示日期:组内最早的拍摄时间(`taken_utc` 前 10 字 = 日期);
/// 组内全无 EXIF 拍摄时间时返回空串,由 UI 显示张数而非假日期。
pub fn group_date(rows: &[PhotoRow], idx: &[usize]) -> String {
    let mut best: Option<&str> = None;
    for i in idx {
        if let Some(t) = rows.get(*i).and_then(|r| r.taken.as_deref()) {
            if best.map(|b| t < b).unwrap_or(true) {
                best = Some(t);
            }
        }
    }
    match best {
        Some(t) if t.len() >= 10 => t[..10].to_string(),
        Some(t) => t.to_string(),
        None => String::new(),
    }
}

/// `photos.mtime`(毫秒)归一成 UNIX 秒,口径与 `MTIME_SQL` 必须一致。
/// 单位混乱是历史遗留:同一列里既有秒也有毫秒,直接比大小会让大的那批永远在前。
fn mtime_secs(mtime: i64) -> i64 {
    if mtime >= 100_000_000_000_000 {
        mtime / 1_000_000
    } else if mtime >= 100_000_000_000 {
        mtime / 1_000
    } else {
        mtime
    }
}

/// 时间线上第一个月份键(按当前排序的第一组):新在前 = 最新月份,
/// 反向 = 最旧月份。时间线分块加载首帧只装这一组(见 `App::lazy_months`)。
///
/// 排序口径与 `load_query` 的 Date 档一致:有 EXIF 拍摄时间优先,
/// 没有时用文件修改时间兜底;两者都没有的行排最后,不参与首组。
/// 月份键是定长 `"YYYY-MM"`,字典序即时间序,`MAX/MIN` 就够,不必
/// 把整个时间键重算一遍再排序。
pub fn first_month_key(store: &Store, reverse: bool) -> Option<String> {
    let (_hidden, hidden_prefixes) = store.hidden_clause();
    let mut where_sql: Vec<String> = Vec::new();
    let mut args: Vec<String> = Vec::new();
    if !hidden_prefixes.is_empty() {
        args.push(db::str_json(&hidden_prefixes));
        where_sql.push(
            "NOT EXISTS (SELECT 1 FROM json_each(?1) AS g WHERE p.parent LIKE g.value ESCAPE '\\')".to_string(),
        );
    }
    let tk = time_key_sql();
    let month_expr = format!("substr({tk}, 1, 7)");
    let agg = if reverse { "MIN" } else { "MAX" };
    let sql = format!(
        "SELECT {agg}({month_expr}) FROM photos p WHERE {}",
        if where_sql.is_empty() {
            "1=1".to_string()
        } else {
            where_sql.join(" AND ")
        }
    );
    let params: Vec<&dyn rusqlite::types::ToSql> =
        args.iter().map(|s| s as &dyn rusqlite::types::ToSql).collect();
    store.read(|conn| {
        conn.query_row(&sql, rusqlite::params_from_iter(params.iter()), |r| r.get(0))
            .ok()
            .flatten()
    })
}

/// 文件修改时间落的月份桶(`"YYYY-MM"`,本地时区)。
/// `mtime <= 0` 返回 None —— 没有权威时间的行不许伪装成 1970 年。
/// 口径与 SQL 侧 `time_key_sql` 一致:归一成秒后按本地时区取月。
fn month_from_mtime(mtime: i64) -> Option<String> {
    use chrono::TimeZone;
    let secs = mtime_secs(mtime);
    if secs <= 0 {
        return None;
    }
    chrono::Local
        .timestamp_opt(secs, 0)
        .latest()
        .map(|d| d.format("%Y-%m").to_string())
}

/// 月份索引:只出分组键、张数、是否只能按文件时间归类,**不取行**。
///
/// 时间线分块时 `rows` 只装已加载月份,分组头却要覆盖全库 —— 用一次
/// SQL 聚合拿全部分组元数据,配合 [`by_month`] 给已加载组填行下标。
/// 过滤谓词与 [`load_query`] 共用,口径不会漂移。
pub fn month_index(store: &Store, filters: &Filters, oldest_first: bool) -> Vec<(String, usize, bool)> {
    let mut param_at = 1usize;
    let (where_sql, args) = query_filter(store, filters, &mut param_at);
    let tk = time_key_sql();
    let sql = format!(
        "SELECT COALESCE(substr({tk}, 1, 7), '') AS m, COUNT(*) AS n,
                SUM(CASE WHEN COALESCE(p.taken_utc,'') <> '' THEN 1 ELSE 0 END) AS dated
         FROM photos p
         {}
         GROUP BY m",
        if where_sql.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", where_sql.join(" AND "))
        }
    );
    let params: Vec<&dyn rusqlite::types::ToSql> =
        args.iter().map(|s| s as &dyn rusqlite::types::ToSql).collect();
    let mut out: Vec<(String, usize, bool)> = store
        .read(|conn| -> Result<Vec<(String, usize, bool)>> {
            let mut st = conn.prepare(&sql)?;
            let rows = st
                .query_map(rusqlite::params_from_iter(params.iter()), |r| {
                    let key: String = r.get(0)?;
                    let n: i64 = r.get(1)?;
                    let dated: i64 = r.get(2)?;
                    Ok((key, n as usize, dated == 0))
                })?
                .filter_map(|r| r.ok())
                .collect();
            Ok(rows)
        })
        .unwrap_or_default();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    if !oldest_first {
        out.reverse();
    }
    // 未知时间组两个方向都沉底(同 `by_month`)。
    if let Some(i) = out.iter().position(|(k, _, _)| k.is_empty()) {
        let u = out.remove(i);
        out.push(u);
    }
    out
}

/// 按月聚合,返回 `(月份键 "YYYY-MM", 行下标, 整组是否只能按文件时间归类)`;
/// 组内保持传入顺序。
///
/// 月键优先取 EXIF 拍摄时间,缺失时按文件修改时间兜底(见 `month_from_mtime`)。
/// `oldest_first=false`(默认)新月份在前。月键只存裸 `"YYYY-MM"`:显示文案由
/// UI 侧格式化,分组与排序不受界面语言影响。
/// 两种时间都没有的单独一组(键为空串),**两个方向都排在末尾** ——
/// 否则它会被倒序翻到时间线最顶上。
pub fn by_month(rows: &[PhotoRow], oldest_first: bool) -> Vec<(String, Vec<usize>, bool)> {
    // 桶值 = (行下标, 组内有 EXIF 拍摄时间的张数);后者决定第三项那个"只能按文件时间"标记。
    let mut buckets: std::collections::BTreeMap<String, (Vec<usize>, usize)> = Default::default();
    let mut undated: Vec<usize> = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        let taken = r.taken.as_deref().filter(|t| t.len() >= 7);
        let key = match (taken, month_from_mtime(r.mtime)) {
            (Some(t), _) => t[..7].to_string(),
            (None, Some(m)) => m,
            (None, None) => {
                undated.push(i);
                continue;
            }
        };
        let e = buckets.entry(key).or_default();
        e.0.push(i);
        if taken.is_some() {
            e.1 += 1;
        }
    }
    let mut out: Vec<(String, Vec<usize>, bool)> = buckets
        .into_iter()
        .map(|(k, (idx, dated))| (k, idx, dated == 0))
        .collect();
    // BTreeMap 出来就是旧月份在前;默认要新在前。空键那组不参与翻转。
    if !oldest_first {
        out.reverse();
    }
    if !undated.is_empty() {
        out.push((String::new(), undated, true));
    }
    out
}

/// 星标（0/1）。
pub fn set_star(store: &Store, id: i64, star: i32) -> Result<()> {
    store.write(|conn| -> Result<()> {
        conn.execute(
            "UPDATE photos SET star=?1 WHERE id=?2",
            rusqlite::params![star, id],
        )?;
        Ok(())
    })?;
    Ok(())
}

/// 重复照片组:按 dHash 精确相等分组(每桶 ≥2 张)。
pub fn dup_groups(store: &Store) -> Result<Vec<(i64, Vec<i64>)>> {
    let rows: Vec<(i64, i64)> = store.read(|conn| -> Result<Vec<(i64, i64)>> {
        let mut st = conn.prepare("SELECT id, dhash FROM photos WHERE dhash IS NOT NULL")?;
        let rows: Vec<(i64, i64)> = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    })?;
    let mut buckets: std::collections::HashMap<i64, Vec<i64>> = Default::default();
    for (id, h) in rows {
        buckets.entry(h).or_default().push(id);
    }
    let mut out: Vec<(i64, Vec<i64>)> = buckets.into_iter().filter(|(_, v)| v.len() > 1).collect();
    out.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.0.cmp(&b.0)));
    Ok(out)
}

/// 从 XMP sidecar 导入单张照片的星标/标签。
/// **DB 权威,仅补空值**:DB 无星标且 XMP 有 → 导入;DB 没有的标签才补。
/// 返回 (是否导入星标, 导入标签数)。
pub fn import_xmp(store: &Store, id: i64, path: &str) -> Result<(bool, usize)> {
    let meta = crate::xmp::read(Path::new(path));
    if meta.star == 0 && meta.tags.is_empty() {
        return Ok((false, 0));
    }
    let cur_star: i32 = store.read(|conn| {
        conn.query_row(
            "SELECT star FROM photos WHERE id=?1",
            rusqlite::params![id],
            |r| r.get(0),
        )
        .unwrap_or(0)
    });
    let cur_tags = tags_of(store, id).unwrap_or_default();
    let mut got_star = false;
    if meta.star > 0 && cur_star == 0 {
        set_star(store, id, 1)?;
        got_star = true;
    }
    let mut n = 0usize;
    for t in &meta.tags {
        if !cur_tags.contains(t) {
            add_tag(store, id, t)?;
            n += 1;
        }
    }
    Ok((got_star, n))
}

/// 批量导入所有未处理照片(`xmp_imported=0`)的 XMP sidecar。
/// 返回 (导入星标的照片数, 导入标签的照片数)。用于启动时静默增量 + 菜单手动触发。
pub fn import_xmp_batch(store: &Store, limit: usize) -> Result<(usize, usize)> {
    // 只处理同目录带 sidecar 的行,口径与 `import_xmp` 一致。
    let pending: Vec<(i64, String)> = sidecar_rows(store, limit);
    if pending.is_empty() {
        return Ok((0, 0));
    }
    let (mut stars, mut tagged) = (0usize, 0usize);
    // 处理过的 id 攒一批再标,免得逐行抢写连接。
    let mut done_ids: Vec<i64> = Vec::with_capacity(pending.len().min(4096));
    for (id, path) in pending {
        let (s, t) = import_xmp(store, id, &path)?;
        if s {
            stars += 1;
        }
        if t > 0 {
            tagged += 1;
        }
        done_ids.push(id);
        if done_ids.len() >= 512 {
            mark_xmp_done(store, &mut done_ids);
        }
    }
    mark_xmp_done(store, &mut done_ids);
    Ok((stars, tagged))
}

/// 待导入 XMP 的行:同目录里存在 `.xmp` 的才进队列(同一父目录只枚举一次)。
fn sidecar_rows(store: &Store, limit: usize) -> Vec<(i64, String)> {
    let rows: Vec<(i64, String)> = store.read(|conn| -> Result<Vec<(i64, String)>> {
        let mut st = conn.prepare("SELECT id, path FROM photos WHERE xmp_imported=0 LIMIT ?1")?;
        let it = st.query_map([limit.min(1_000_000_000) as i64], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
        Ok(it.filter_map(|r| r.ok()).collect())
    }).unwrap_or_default();
    let mut dirs: std::collections::HashSet<std::path::PathBuf> = std::collections::HashSet::new();
    for (_, path) in &rows {
        if let Some(d) = std::path::Path::new(path).parent() {
            dirs.insert(d.to_path_buf());
        }
    }
    // 目录 → 有没有 .xmp:一次枚举判完,不对每个文件单独试错 open。
    let mut has_xmp: std::collections::HashMap<std::path::PathBuf, bool> =
        std::collections::HashMap::with_capacity(dirs.len());
    for d in &dirs {
        let hit = std::fs::read_dir(d)
            .map(|rd| {
                rd.flatten().any(|e| {
                    e.path()
                        .extension()
                        .map(|x| x.eq_ignore_ascii_case("xmp"))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false);
        has_xmp.insert(d.clone(), hit);
    }
    rows.into_iter()
        .filter(|(_, path)| {
            std::path::Path::new(path)
                .parent()
                .map(|d| has_xmp.get(d).copied().unwrap_or(false))
                .unwrap_or(false)
        })
        .collect()
}

/// 一批 id 一次性标成已导入(单事务)。
fn mark_xmp_done(store: &Store, ids: &mut Vec<i64>) {
    if ids.is_empty() {
        return;
    }
    let batch = std::mem::take(ids);
    let _ = store.write(move |conn| -> Result<()> {
        let mut st = conn.prepare_cached("UPDATE photos SET xmp_imported=1 WHERE id=?1")?;
        for id in &batch {
            st.execute(rusqlite::params![id])?;
        }
        Ok(())
    });
}

/// 近似重复分组:dHash Hamming 距离 ≤ max_dist 的照片并为一组(并查集)。
/// 返回 (组内最小 id 作 key, 成员 id 升序),仅含 ≥2 张的组,按组大小降序。
/// 复杂度 O(n²·popcount);万张级约 0.2s,同步可接受(仅用户勾选时触发)。
pub fn dup_groups_near(store: &Store, max_dist: u32) -> Result<Vec<(i64, Vec<i64>)>> {
    let rows: Vec<(i64, u64)> = store.read(|conn| -> Result<Vec<(i64, u64)>> {
        let mut st = conn.prepare("SELECT id, dhash FROM photos WHERE dhash IS NOT NULL")?;
        let rows: Vec<(i64, u64)> = st
            .query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? as u64))
            })?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    })?;
    let n = rows.len();
    let mut parent: Vec<usize> = (0..n).collect();

    fn find(p: &mut Vec<usize>, x: usize) -> usize {
        let mut r = x;
        while p[r] != r {
            r = p[r];
        }
        let mut c = x;
        while p[c] != c {
            let next = p[c];
            p[c] = r;
            c = next;
        }
        r
    }

    for i in 0..n {
        for j in (i + 1)..n {
            if crate::hash::hamming(rows[i].1, rows[j].1) <= max_dist {
                let (ri, rj) = (find(&mut parent, i), find(&mut parent, j));
                if ri != rj {
                    parent[ri] = rj;
                }
            }
        }
    }
    let mut groups: std::collections::HashMap<usize, Vec<i64>> = Default::default();
    for (i, (id, _)) in rows.iter().enumerate() {
        groups.entry(find(&mut parent, i)).or_default().push(*id);
    }
    let mut out: Vec<(i64, Vec<i64>)> = groups
        .into_iter()
        .filter(|(_, v)| v.len() > 1)
        .map(|(_, mut v)| {
            v.sort();
            let key = v[0];
            (key, v)
        })
        .collect();
    out.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.0.cmp(&b.0)));
    Ok(out)
}

/// 加标签(不存在则创建),并挂到照片。
pub fn add_tag(store: &Store, id: i64, name: &str) -> Result<()> {
    store.write(|conn| -> Result<()> {
        conn.execute(
            "INSERT OR IGNORE INTO tags(name) VALUES(?1)",
            rusqlite::params![name],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO photo_tags(photo_id, tag_id)
             SELECT ?1, id FROM tags WHERE name=?2",
            rusqlite::params![id, name],
        )?;
        crate::db::recompute_tag_parents(conn)?;
        Ok(())
    })?;
    Ok(())
}

/// 解除一条标签关联;标签本身保留(其他照片可能仍在用)。
pub fn remove_tag(store: &Store, id: i64, name: &str) -> Result<()> {
    store.write(|conn| -> Result<()> {
        conn.execute(
            "DELETE FROM photo_tags WHERE photo_id=?1 AND tag_id
             IN (SELECT id FROM tags WHERE name=?2)",
            rusqlite::params![id, name],
        )?;
        Ok(())
    })?;
    Ok(())
}

/// 全库重命名标签,返回受影响的照片 id 供调用方同步 sidecar。
pub fn rename_tag(store: &Store, old: &str, new: &str) -> Result<Vec<i64>> {
    let new = new.trim();
    if new.is_empty() || new == old {
        anyhow::bail!("名称无效");
    }
    let ids = photos_by_tag(store, old)?;
    store.write(|conn| -> Result<()> {
        let tx = conn.transaction()?;
        let dup: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM tags WHERE name=?1)",
            rusqlite::params![new],
            |r| r.get(0),
        )?;
        if dup {
            anyhow::bail!("名称已存在");
        }
        // 子路径随父名一起改,否则分组会断链。
        tx.execute(
            "UPDATE tags SET name = ?1 || substr(name, length(?2)+1)
              WHERE substr(name, 1, length(?2)) = ?2",
            rusqlite::params![format!("{new}/"), format!("{old}/")],
        )?;
        let n = tx.execute(
            "UPDATE tags SET name=?1 WHERE name=?2",
            rusqlite::params![new, old],
        )?;
        if n == 0 {
            anyhow::bail!("标签不存在");
        }
        crate::db::recompute_tag_parents(&tx)?;
        tx.commit()?;
        Ok(())
    })?;
    Ok(ids)
}

/// 全库删除标签及其子标签(先清关联再删标签行),返回受影响的照片 id。
pub fn delete_tag(store: &Store, name: &str) -> Result<Vec<i64>> {
    let ids = photos_by_tag(store, name)?;
    store.write(|conn| -> Result<()> {
        let tx = conn.transaction()?;
        let prefix = format!("{name}/");
        let cond = "name=?1 OR substr(name,1,length(?2))=?2";
        tx.execute(
            &format!("DELETE FROM photo_tags WHERE tag_id IN (SELECT id FROM tags WHERE {cond})"),
            rusqlite::params![name, prefix],
        )?;
        tx.execute(
            &format!("DELETE FROM tags WHERE {cond}"),
            rusqlite::params![name, prefix],
        )?;
        crate::db::recompute_tag_parents(&tx)?;
        tx.commit()?;
        Ok(())
    })?;
    Ok(ids)
}

/// 某目录下**已入库**的照片路径集合。
/// 导入页用它把"已经在图库里"的行标出来 —— 列目录读的是文件系统,
/// 不查库就分不清"新照片"和"早就索引过的"。
pub fn indexed_paths_in(store: &Store, folder: &str) -> std::collections::HashSet<String> {
    store.read(|conn| {
        let mut st = match conn.prepare("SELECT path FROM photos WHERE parent=?1") {
            Ok(s) => s,
            Err(_) => return std::collections::HashSet::new(),
        };
        st.query_map([folder], |r| r.get::<_, String>(0))
            .map(|rows| rows.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    })
}

/// 竖排列出照片的所有标签名。
pub fn tags_of(store: &Store, id: i64) -> Result<Vec<String>> {
    store.read(|conn| -> Result<Vec<String>> {
        let mut st = conn.prepare(
            "SELECT t.name FROM tags t JOIN photo_tags pt ON pt.tag_id=t.id
             WHERE pt.photo_id=?1 ORDER BY t.name",
        )?;
        let rows: Vec<String> = st
            .query_map([id], |r| r.get(0))?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    })
}

/// 批量取多张照片的标签名:名单绑 JSON 数组、SQL 侧 json_each 展开(免逐张 N+1)。
pub fn tags_of_many(store: &Store, ids: &[i64]) -> Result<HashMap<i64, Vec<String>>> {
    let mut map: HashMap<i64, Vec<String>> = HashMap::new();
    if ids.is_empty() {
        return Ok(map);
    }
    for chunk in ids.chunks(4096) {
        let json = format!(
            "[{}]",
            chunk.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",")
        );
        let part = store.read(|conn| -> Result<Vec<(i64, String)>> {
            let mut st = conn.prepare(
                "SELECT pt.photo_id, t.name FROM photo_tags pt JOIN tags t ON t.id=pt.tag_id
                 WHERE pt.photo_id IN (SELECT value FROM json_each(?1)) ORDER BY pt.photo_id, t.name",
            )?;
            let rows = st
                .query_map([json.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))?
                .filter_map(|r| r.ok())
                .collect::<Vec<_>>();
            Ok(rows)
        })?;
        for (id, name) in part {
            map.entry(id).or_default().push(name);
        }
    }
    Ok(map)
}

/// 标签及照片数、颜色(视图 > 标签 左侧列表面板)。
/// color 对应彩色标签(color:red..gray),None = 无颜色。
#[derive(Clone, Debug)]
pub struct TagInfo {
    pub name: String,
    pub color: Option<String>,
    pub count: usize,
}

pub fn all_tags(store: &Store) -> Result<Vec<TagInfo>> {
    store.read(|conn| -> Result<Vec<TagInfo>> {
        let mut st = conn.prepare(
            "SELECT t.name, t.color, COUNT(pt.photo_id) AS n FROM tags t
             LEFT JOIN photo_tags pt ON pt.tag_id=t.id
             GROUP BY t.id ORDER BY t.name",
        )?;
        let rows: Vec<TagInfo> = st
            .query_map([], |r| {
                Ok(TagInfo {
                    name: r.get::<_, String>(0)?,
                    color: r.get::<_, Option<String>>(1)?,
                    count: r.get::<_, usize>(2)?,
                })
            })?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    })
}

/// 设置/清除标签颜色(颜色面板;None = 无颜色)。
pub fn set_tag_color(store: &Store, name: &str, color: Option<&str>) -> Result<()> {
    store.write(|conn| -> Result<()> {
        conn.execute(
            "UPDATE tags SET color=?1 WHERE name=?2",
            rusqlite::params![color, name],
        )?;
        Ok(())
    })?;
    Ok(())
}

/// 某标签及其整棵子树下的照片 id 列表,按 id 升序。
pub fn photos_by_tag(store: &Store, tag: &str) -> Result<Vec<i64>> {
    store.read(|conn| -> Result<Vec<i64>> {
        let prefix = format!("{tag}/");
        let mut st = conn.prepare(
            "WITH RECURSIVE sub(id) AS (
                SELECT id FROM tags WHERE name=?1
                UNION
                SELECT t.id FROM tags t JOIN sub s ON t.parent_id=s.id
             )
             SELECT DISTINCT pt.photo_id FROM photo_tags pt
              WHERE pt.tag_id IN (SELECT id FROM sub)
                 OR pt.tag_id IN (SELECT id FROM tags WHERE substr(name,1,length(?2))=?2)
              ORDER BY pt.photo_id",
        )?;
        let rows: Vec<i64> = st
            .query_map(rusqlite::params![tag, prefix], |r| r.get(0))?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    })
}

/// 从图库索引移除照片:只删索引行(photo_tags/faces/face_templates/photos),
/// 绝不删除磁盘上的原文件。对应菜单 编辑 > 从图库中移除。
pub fn remove_photos(store: &Store, ids: &[i64]) -> Result<()> {
    store.write(|conn| -> Result<()> {
        let tx = conn.unchecked_transaction()?;
        {
            let mut st_tags = tx.prepare_cached("DELETE FROM photo_tags WHERE photo_id=?1")?;
            let mut st_album = tx.prepare_cached("DELETE FROM album_photos WHERE photo_id=?1")?;
            let mut st_jobs = tx.prepare_cached("DELETE FROM ai_jobs WHERE photo_id=?1")?;
            let mut st_state = tx.prepare_cached("DELETE FROM ai_state WHERE photo_id=?1")?;
            let mut st_failed = tx.prepare_cached("DELETE FROM ai_failed WHERE photo_id=?1")?;
            let mut st_auto = tx.prepare_cached("DELETE FROM auto_tags WHERE photo_id=?1")?;
            let mut st_vec = tx.prepare_cached("DELETE FROM clips_vec WHERE photo_id=?1")?;
            let mut st_ocr_seg =
                tx.prepare_cached("SELECT seg FROM ocr_docs WHERE photo_id=?1")?;
            let mut st_fts = tx.prepare_cached(
                "INSERT INTO ocr_fts(ocr_fts, rowid, seg) VALUES('delete', ?1, ?2)",
            )?;
            let mut st_docs = tx.prepare_cached("DELETE FROM ocr_docs WHERE photo_id=?1")?;
            let mut st_boxes = tx.prepare_cached("DELETE FROM ocr_boxes WHERE photo_id=?1")?;
            let mut st_ft = tx.prepare_cached(
                "DELETE FROM face_templates WHERE face_id IN
                 (SELECT id FROM faces WHERE photo_id=?1)",
            )?;
            let mut st_faces = tx.prepare_cached("DELETE FROM faces WHERE photo_id=?1")?;
            let mut st_clips = tx.prepare_cached("DELETE FROM clips WHERE photo_id=?1")?;
            let mut st_clips_cn = tx.prepare_cached("DELETE FROM clips_cn WHERE photo_id=?1")?;
            let mut st_photos = tx.prepare_cached("DELETE FROM photos WHERE id=?1")?;
            for id in ids {
                // FTS 是外部内容表,删正文前要按原分词发一次 delete。
                if let Ok(seg) =
                    st_ocr_seg.query_row(rusqlite::params![id], |r| r.get::<_, String>(0))
                {
                    let _ = st_fts.execute(rusqlite::params![id, seg]);
                }
                st_tags.execute(rusqlite::params![id])?;
                st_album.execute(rusqlite::params![id])?;
                st_jobs.execute(rusqlite::params![id])?;
                st_state.execute(rusqlite::params![id])?;
                st_failed.execute(rusqlite::params![id])?;
                st_auto.execute(rusqlite::params![id])?;
                st_vec.execute(rusqlite::params![id])?;
                st_docs.execute(rusqlite::params![id])?;
                st_boxes.execute(rusqlite::params![id])?;
                st_clips.execute(rusqlite::params![id])?;
                st_clips_cn.execute(rusqlite::params![id])?;
                st_ft.execute(rusqlite::params![id])?;
                st_faces.execute(rusqlite::params![id])?;
                st_photos.execute(rusqlite::params![id])?;
            }
        }
        tx.commit()?;
        Ok(())
    })?;
    Ok(())
}

/// LIKE 通配符转义(与 db.rs 同规则;路径名里的 %/_ 不当模式符)。
fn like_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// 带 GPS 的照片点(KML 导出用;按路径排序稳定输出)。
pub struct GpsPoint {
    pub path: String,
    pub taken: Option<String>,
    pub star: i32,
    pub lat: f64,
    pub lon: f64,
}

pub fn gps_points(store: &Store) -> Result<Vec<GpsPoint>> {
    store.read(|conn| -> Result<Vec<GpsPoint>> {
        let mut st = conn.prepare(
            "SELECT path, taken_utc, star, lat, lon FROM photos
             WHERE lat IS NOT NULL AND lon IS NOT NULL ORDER BY path",
        )?;
        let rows: Vec<GpsPoint> = st
            .query_map([], |r| {
                Ok(GpsPoint {
                    path: r.get(0)?,
                    taken: r.get(1)?,
                    star: r.get(2)?,
                    lat: r.get(3)?,
                    lon: r.get(4)?,
                })
            })?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Store;

    fn one_photo(store: &Store) -> i64 {
        let c = store.test_conn();
        c.execute(
            "INSERT INTO photos(path,parent,mtime,size) VALUES('a.jpg','.',0,0)",
            [],
        )
        .unwrap();
        c.last_insert_rowid()
    }

    /// 复核修复:删除标签后 DB 关联必须真正消失(此前 XMP 残留会把标签复活回 DB)。
    #[test]
    fn tag_add_remove_roundtrip() {
        let store = Store::open_mem().unwrap();
        let id = one_photo(&store);
        add_tag(&store, id, "cat").unwrap();
        add_tag(&store, id, "dog").unwrap();
        assert_eq!(
            tags_of(&store, id).unwrap(),
            vec!["cat".to_string(), "dog".to_string()]
        );
        remove_tag(&store, id, "cat").unwrap();
        assert_eq!(tags_of(&store, id).unwrap(), vec!["dog".to_string()]);
        remove_tag(&store, id, "dog").unwrap();
        assert!(tags_of(&store, id).unwrap().is_empty());
    }

    /// 批量取标签与逐张取等价:多张多标签、无标签照片不占位、空名单返回空表。
    #[test]
    fn tags_of_many_matches_one_by_one() {
        let store = Store::open_mem().unwrap();
        let a = one_photo(&store);
        let b = {
            let c = store.test_conn();
            c.execute(
                "INSERT INTO photos(path,parent,mtime,size) VALUES('b.jpg','.',0,0)",
                [],
            )
            .unwrap();
            c.last_insert_rowid()
        };
        let c = {
            let c = store.test_conn();
            c.execute(
                "INSERT INTO photos(path,parent,mtime,size) VALUES('c.jpg','.',0,0)",
                [],
            )
            .unwrap();
            c.last_insert_rowid()
        };
        add_tag(&store, a, "cat").unwrap();
        add_tag(&store, a, "dog").unwrap();
        add_tag(&store, b, "cat").unwrap();
        let m = tags_of_many(&store, &[a, b, c]).unwrap();
        assert_eq!(m[&a], vec!["cat".to_string(), "dog".to_string()]);
        assert_eq!(m[&b], vec!["cat".to_string()]);
        assert!(!m.contains_key(&c), "无标签照片不应占位");
        assert!(tags_of_many(&store, &[]).unwrap().is_empty());
    }

    /// 视图 > 标签:列表面板计数与过滤查询一致(含未使用标签计数为 0)。
    #[test]
    fn all_tags_and_photos_by_tag() {
        let store = Store::open_mem().unwrap();
        let id = one_photo(&store);
        add_tag(&store, id, "cat").unwrap();
        add_tag(&store, id, "cat").unwrap(); // 幂等
        let tags = all_tags(&store).unwrap();
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, "cat");
        assert_eq!(tags[0].count, 1);
        assert_eq!(photos_by_tag(&store, "cat").unwrap(), vec![id]);
        assert!(photos_by_tag(&store, "missing").unwrap().is_empty());
    }

    /// 全库重命名/删除标签:关联不丢、旧名不残留、重名被拒。
    #[test]
    fn tag_rename_and_delete_keep_relations() {
        let store = Store::open_mem().unwrap();
        let a = one_photo(&store);
        let b = {
            let c = store.test_conn();
            c.execute(
                "INSERT INTO photos(path,parent,mtime,size) VALUES('b.jpg','.',0,0)",
                [],
            )
            .unwrap();
            c.last_insert_rowid()
        };
        add_tag(&store, a, "cat").unwrap();
        add_tag(&store, b, "cat").unwrap();
        add_tag(&store, a, "dog").unwrap();
        assert!(rename_tag(&store, "cat", "dog").is_err(), "重名必须拒绝");
        assert!(rename_tag(&store, "cat", "  ").is_err(), "空名必须拒绝");
        let ids = rename_tag(&store, "cat", "feline").unwrap();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&a) && ids.contains(&b));
        assert!(photos_by_tag(&store, "cat").unwrap().is_empty());
        assert_eq!(photos_by_tag(&store, "feline").unwrap().len(), 2);
        assert_eq!(tags_of(&store, a).unwrap(), vec!["dog".to_string(), "feline".to_string()]);
        let gone = delete_tag(&store, "feline").unwrap();
        assert_eq!(gone.len(), 2);
        assert!(all_tags(&store).unwrap().iter().all(|t| t.name != "feline"));
        assert_eq!(tags_of(&store, b).unwrap(), Vec::<String>::new());
        assert_eq!(tags_of(&store, a).unwrap(), vec!["dog".to_string()]);
    }

    /// 虚拟两级标签:父名命中整棵子树,改父名时子路径一起改。
    #[test]
    fn tag_tree_prefix_queries_and_rename_cascade() {
        let store = Store::open_mem().unwrap();
        let a = one_photo(&store);
        let extra = |path: &str| -> i64 {
            let c = store.test_conn();
            c.execute(
                "INSERT INTO photos(path,parent,mtime,size) VALUES(?1,'.',0,0)",
                rusqlite::params![path],
            )
            .unwrap();
            c.last_insert_rowid()
        };
        let b = extra("b.jpg");
        let c = extra("c.jpg");
        add_tag(&store, a, "人物").unwrap();
        add_tag(&store, b, "人物/自拍").unwrap();
        add_tag(&store, c, "人物/合影").unwrap();
        assert_eq!(photos_by_tag(&store, "人物").unwrap().len(), 3);
        assert_eq!(photos_by_tag(&store, "人物/自拍").unwrap(), vec![b]);
        rename_tag(&store, "人物", "人像").unwrap();
        let names: Vec<String> = all_tags(&store)
            .unwrap()
            .into_iter()
            .map(|x| x.name)
            .collect();
        assert!(names.contains(&"人像".to_string()));
        assert!(names.contains(&"人像/自拍".to_string()));
        assert!(names.contains(&"人像/合影".to_string()));
        assert!(names.iter().all(|n| !n.starts_with("人物")));
        assert_eq!(photos_by_tag(&store, "人像").unwrap().len(), 3);
        delete_tag(&store, "人像").unwrap();
        assert_eq!(tags_of(&store, a).unwrap(), Vec::<String>::new());
        assert_eq!(tags_of(&store, b).unwrap(), Vec::<String>::new());
        assert_eq!(tags_of(&store, c).unwrap(), Vec::<String>::new());
        assert!(all_tags(&store).unwrap().iter().all(|t| !t.name.starts_with("人像")));
    }

    /// 真父子树:parent_id 挂最长祖先,递归查询命中整棵子树。
    #[test]
    fn tag_parent_chain_and_recursive_subtree() {
        let store = Store::open_mem().unwrap();
        let a = one_photo(&store);
        let b = {
            let c = store.test_conn();
            c.execute("INSERT INTO photos(path,parent,mtime,size) VALUES('b.jpg','.',0,0)", [])
                .unwrap();
            c.last_insert_rowid()
        };
        add_tag(&store, a, "旅行").unwrap();
        add_tag(&store, a, "旅行/2024").unwrap();
        add_tag(&store, b, "旅行/2024/北京").unwrap();
        let parent_id: Option<i64> = store.test_conn().query_row(
            "SELECT parent_id FROM tags WHERE name='旅行/2024/北京'", [], |r| r.get(0),
        ).unwrap();
        let expect: i64 = store.test_conn().query_row(
            "SELECT id FROM tags WHERE name='旅行/2024'", [], |r| r.get(0),
        ).unwrap();
        assert_eq!(parent_id, Some(expect), "子节点应挂到最长已存在祖先");
        assert_eq!(photos_by_tag(&store, "旅行").unwrap(), vec![a, b]);
        assert_eq!(photos_by_tag(&store, "旅行/2024").unwrap(), vec![a, b]);
        assert_eq!(photos_by_tag(&store, "旅行/2024/北京").unwrap(), vec![b]);
        rename_tag(&store, "旅行/2024", "旅行/2025").unwrap();
        let rebuilt: Option<i64> = store.test_conn().query_row(
            "SELECT parent_id FROM tags WHERE name='旅行/2025/北京'", [], |r| r.get(0),
        ).unwrap();
        assert!(rebuilt.is_some(), "改名后父链要重算");
        assert_eq!(photos_by_tag(&store, "旅行/2025").unwrap(), vec![a, b]);
    }

    /// P0 固化:star 列读写链路(load_all SELECT / set_star UPDATE)。
    #[test]
    fn star_set_and_read_back() {
        let store = Store::open_mem().unwrap();
        let id = one_photo(&store);
        set_star(&store, id, 1).unwrap();
        let rows = load_all(&store).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].star, 1);
        set_star(&store, id, 0).unwrap();
        assert_eq!(load_all(&store).unwrap()[0].star, 0);
    }

    /// 彩色标签 set/读回(color:red..gray)。
    #[test]
    fn tag_color_roundtrip() {
        let store = Store::open_mem().unwrap();
        let id = one_photo(&store);
        add_tag(&store, id, "海边").unwrap();
        assert!(all_tags(&store).unwrap()[0].color.is_none());
        set_tag_color(&store, "海边", Some("blue")).unwrap();
        let tags = all_tags(&store).unwrap();
        assert_eq!(tags[0].color.as_deref(), Some("blue"));
        assert_eq!(tags[0].count, 1);
        set_tag_color(&store, "海边", None).unwrap();
        assert!(all_tags(&store).unwrap()[0].color.is_none());
    }

    /// 按文件夹移除索引(含子文件夹),别的文件夹不受影响。
    #[test]
    fn remove_dir_subtree_takes_whole_branch() {
        let store = Store::open_mem().unwrap();
        let c = store.test_conn();
        c.execute(
            "INSERT INTO photos(path,parent,mtime,size) VALUES('/d/a.jpg','/d',0,0)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO photos(path,parent,mtime,size) VALUES('/d/sub/b.jpg','/d/sub',0,0)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO photos(path,parent,mtime,size) VALUES('/e/c.jpg','/e',0,0)",
            [],
        )
        .unwrap();
        drop(c);
        let n = store.remove_dir_subtree("/d").unwrap();
        assert_eq!(n, 2, "应移除 /d 与 /d/sub 两张");
        let left = load_all(&store).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].path, "/e/c.jpg");
    }

    /// remove_photos 必须同时清 clips 行(外键 cascade 未开)。
    #[test]
    fn remove_photos_clears_clips() {
        let store = Store::open_mem().unwrap();
        let id = one_photo(&store);
        store
            .test_conn()
            .execute(
                "INSERT INTO clips(photo_id,dim,vec) VALUES(?1,2,X'0000803f0000003f')",
                rusqlite::params![id],
            )
            .unwrap();
        let n: i64 = store
            .test_conn()
            .query_row("SELECT COUNT(*) FROM clips", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        store
            .test_conn()
            .execute_batch(&format!(
                "INSERT INTO ai_jobs(stage,photo_id,priority,enqueued_ts,attempts)
                   VALUES('clip',{id},6,0,0);
                 INSERT INTO ai_state(photo_id,stage,model_ver,done_ts) VALUES({id},'clip','v1',0);
                 INSERT INTO auto_tags(photo_id,label_id,score,model_ver) VALUES({id},1,0.9,'v1');
                 INSERT INTO clips_vec(photo_id,ver,dim,embedding)
                   VALUES({id},'v1',2,X'0000803f00000000');
                 INSERT INTO ocr_docs(photo_id,text,seg,line_count,char_count,model_ver,done_ts)
                   VALUES({id},'发票','发票',1,2,'v1',0);
                 INSERT INTO ocr_fts(rowid,seg) VALUES({id},'发票');
                 INSERT INTO albums(id,name,ts) VALUES(1,'a',0);
                 INSERT INTO album_photos(album_id,photo_id) VALUES(1,{id});"
            ))
            .unwrap();
        remove_photos(&store, &[id]).unwrap();
        for sql in [
            "SELECT COUNT(*) FROM clips",
            "SELECT COUNT(*) FROM ai_jobs",
            "SELECT COUNT(*) FROM ai_state",
            "SELECT COUNT(*) FROM auto_tags",
            "SELECT COUNT(*) FROM clips_vec",
            "SELECT COUNT(*) FROM ocr_docs",
            "SELECT COUNT(*) FROM ocr_fts",
            "SELECT COUNT(*) FROM album_photos",
        ] {
            let left: i64 = store
                .test_conn()
                .query_row(sql, [], |r| r.get(0))
                .unwrap();
            assert_eq!(left, 0, "{sql} 应随照片索引一并清空");
        }
    }

    /// GPS 点查询(有/无坐标过滤)。
    #[test]
    fn gps_points_query() {
        let store = Store::open_mem().unwrap();
        let c = store.test_conn();
        c.execute("INSERT INTO photos(path,parent,mtime,size,lat,lon) VALUES('/a.jpg','.',0,0,31.24,121.47)", []).unwrap();
        c.execute(
            "INSERT INTO photos(path,parent,mtime,size) VALUES('/b.jpg','.',0,0)",
            [],
        )
        .unwrap();
        drop(c);
        let pts = gps_points(&store).unwrap();
        assert_eq!(pts.len(), 1);
        assert!((pts[0].lat - 31.24).abs() < 1e-9);
        assert_eq!(pts[0].path, "/a.jpg");
    }

    /// XMP 导入 — sidecar 星标/标签补入 DB;**一次性**(xmp_imported 标记),
    /// 用户在 app 内清空后不得被 sidecar 复活(同 P0 删标签复活语义),重置标记才重导。
    #[test]
    fn import_xmp_fills_empty_db_only() {
        let dir = std::env::temp_dir().join(format!("rk-xmp-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p1 = dir.join("a.jpg");
        std::fs::write(&p1, b"x").unwrap();
        crate::xmp::write(
            &p1,
            &crate::xmp::Meta {
                star: 1,
                tags: vec!["cat".into()],
            },
        )
        .unwrap();

        let store = Store::open_mem().unwrap();
        let id = one_photo(&store);
        store
            .test_conn()
            .execute(
                "UPDATE photos SET path=?1 WHERE id=?2",
                rusqlite::params![p1.to_string_lossy(), id],
            )
            .unwrap();

        // 1. DB 空 → 经 batch 导入并标记
        let (stars, tagged) = import_xmp_batch(&store, 100).unwrap();
        assert_eq!((stars, tagged), (1, 1));
        assert_eq!(load_all(&store).unwrap()[0].star, 1);
        assert_eq!(tags_of(&store, id).unwrap(), vec!["cat".to_string()]);

        // 2. 已导入过(xmp_imported=1):用户在 app 内清空 → batch 不得复活
        set_star(&store, id, 0).unwrap();
        remove_tag(&store, id, "cat").unwrap();
        let (s2, t2) = import_xmp_batch(&store, 100).unwrap();
        assert_eq!((s2, t2), (0, 0), "已导入过的照片不得被 sidecar 复活");
        assert_eq!(load_all(&store).unwrap()[0].star, 0);
        assert!(tags_of(&store, id).unwrap().is_empty());

        // 3. 重置标记 → 合理重导(仅补 DB 空值)
        store
            .test_conn()
            .execute(
                "UPDATE photos SET xmp_imported=0 WHERE id=?1",
                rusqlite::params![id],
            )
            .unwrap();
        let (s3, t3) = import_xmp_batch(&store, 100).unwrap();
        assert_eq!((s3, t3), (1, 1));

        // 4. 同目录没有 sidecar 的行不进队列,`xmp_imported` 原样留着。
        let dir2 = dir.join("noside");
        std::fs::create_dir_all(&dir2).unwrap();
        let p2 = dir2.join("b.jpg");
        std::fs::write(&p2, b"x").unwrap();
        let id2 = one_photo(&store);
        store
            .test_conn()
            .execute(
                "UPDATE photos SET path=?1 WHERE id=?2",
                rusqlite::params![p2.to_string_lossy(), id2],
            )
            .unwrap();
        let (s4, t4) = import_xmp_batch(&store, 100).unwrap();
        assert_eq!((s4, t4), (0, 0));
        assert_eq!(
            one_flag(&store, id2),
            0,
            "目录里没有 sidecar 时不该把行标成已导入"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 取某行的 `xmp_imported` 标记。
    fn one_flag(store: &Store, id: i64) -> i64 {
        store
            .test_conn()
            .query_row(
                "SELECT xmp_imported FROM photos WHERE id=?1",
                rusqlite::params![id],
                |r| r.get(0),
            )
            .unwrap()
    }

    /// 近似重复分组 — hamming ≤ 阈值并簇;阈值越小组越拆得细。
    #[test]
    fn dup_groups_near_threshold() {
        let store = Store::open_mem().unwrap();
        {
            let c = store.test_conn();
            // 3 张照片:a=0x00,b=0x01(与 a 距 1),c=0x0f(与 a 距 4)
            c.execute(
                "INSERT INTO photos(id,path,parent,mtime,size,dhash) VALUES(1,'a.jpg','.',0,0,0)",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO photos(id,path,parent,mtime,size,dhash) VALUES(2,'b.jpg','.',0,0,1)",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO photos(id,path,parent,mtime,size,dhash) VALUES(3,'c.jpg','.',0,0,15)",
                [],
            )
            .unwrap();
            // 单独一张(不应成组)
            c.execute(
                "INSERT INTO photos(id,path,parent,mtime,size,dhash) VALUES(4,'d.jpg','.',0,0,-1)",
                [],
            )
            .unwrap();
        }
        // max_dist=1:{a,b} 一组;c、d 单独
        let g = dup_groups_near(&store, 1).unwrap();
        assert_eq!(g.len(), 1, "阈值 1 应只有 a/b 一组: {g:?}");
        assert_eq!(g[0].1, vec![1, 2]);
        // max_dist=5:{a,b,c} 全并(transitive);d 单独
        let g2 = dup_groups_near(&store, 5).unwrap();
        assert_eq!(g2.len(), 1);
        assert_eq!(g2[0].1, vec![1, 2, 3], "距离可传递: a~c 距 4 ≤ 5");
        // max_dist=0:退化为精确相等
        let g0 = dup_groups_near(&store, 0).unwrap();
        assert!(g0.is_empty(), "阈值 0 无相等哈希 → 空");
    }

    /// 造一条属性可控的照片行(排序/过滤/组头测试用)。
    /// `lat` 为 Some 时经度固定填一个值,只用于区分"有/无 GPS"。
    #[allow(clippy::too_many_arguments)]
    fn insert_photo(
        store: &Store,
        path: &str,
        parent: &str,
        taken: Option<&str>,
        star: i32,
        kind: i32,
        mtime: i64,
        size: i64,
        lat: Option<f64>,
    ) -> i64 {
        let c = store.test_conn();
        c.execute(
            "INSERT INTO photos(path,parent,mtime,size,star,kind,taken_utc,lat,lon)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            rusqlite::params![
                path,
                parent,
                mtime,
                size,
                star,
                kind,
                taken,
                lat,
                lat.map(|_| 121.47)
            ],
        )
        .unwrap();
        c.last_insert_rowid()
    }

    fn add_face(store: &Store, photo_id: i64, ignored: i32) {
        store
            .test_conn()
            .execute(
                "INSERT INTO faces(photo_id,x1,y1,x2,y2,ignored) VALUES(?1,0.1,0.1,0.5,0.5,?2)",
                rusqlite::params![photo_id, ignored],
            )
            .unwrap();
    }

    /// 隐藏目录:默认整棵子树不进视图,勾「显示隐藏的文件夹」才放回。
    #[test]
    fn hidden_dir_subtree_is_excluded_unless_shown() {
        let store = Store::open_mem().unwrap();
        let hidden = insert_photo(
            &store,
            "/pic/a/1.jpg",
            "/pic/a",
            Some("2024-01-01T00:00:00"),
            0,
            0,
            10,
            100,
            None,
        );
        let deep = insert_photo(
            &store,
            "/pic/a/b/2.jpg",
            "/pic/a/b",
            Some("2024-01-02T00:00:00"),
            0,
            0,
            10,
            100,
            None,
        );
        let sibling = insert_photo(
            &store,
            "/pic/ab/3.jpg",
            "/pic/ab",
            Some("2024-01-03T00:00:00"),
            0,
            0,
            10,
            100,
            None,
        );
        store.hide_dir("/pic/a").unwrap();
        let ids = |f: &Filters| {
            load_query(&store, SortBy::Name, false, f, &[])
                .unwrap()
                .into_iter()
                .map(|r| r.id)
                .collect::<Vec<i64>>()
        };
        assert_eq!(
            ids(&Filters::default()),
            vec![sibling],
            "子树整棵不进视图,同级前缀目录不受影响"
        );
        let mut show = Filters::default();
        show.show_hidden = true;
        assert_eq!(ids(&show), vec![hidden, deep, sibling]);
    }

    /// 隐藏开关不占过滤设置串的位,谓词里也不得出现路径字面量。
    #[test]
    fn show_hidden_is_not_a_filter_flag() {
        let mut f = Filters::default();
        assert!(!f.show_hidden, "默认不显示隐藏目录");
        assert!(f.is_none(), "无过滤时视图不过滤任何行");
        f.show_hidden = true;
        assert!(f.is_none(), "隐藏开关不算过滤");
        assert_eq!(f.as_setting(), "0000", "隐藏开关不进设置串");
        assert_eq!(Filters::from_setting(&f.as_setting()).as_setting(), "0000");
        let clause = crate::db::HIDDEN_DIR_CLAUSE;
        assert!(clause.contains("NOT EXISTS") && clause.contains("dir_hidden"));
        assert!(!clause.contains('/'), "谓词里不得出现路径字面量");
    }

    /// 工具栏四个过滤开关:各自精确圈定行,可叠加,全关时不过滤。
    /// 「只显示人物头像」必须忽略 `ignored=1` 的人脸(用户已忽略的不算)。
    #[test]
    fn load_query_filters_isolate_rows() {
        let store = Store::open_mem().unwrap();
        let starred = insert_photo(
            &store,
            "/p/1star.jpg",
            "/p",
            Some("2024-01-01T00:00:00"),
            2,
            0,
            10,
            100,
            None,
        );
        let faced = insert_photo(
            &store,
            "/p/2face.jpg",
            "/p",
            Some("2024-01-02T00:00:00"),
            0,
            0,
            20,
            200,
            None,
        );
        let movie = insert_photo(
            &store,
            "/p/3movie.mp4",
            "/p",
            Some("2024-01-03T00:00:00"),
            0,
            1,
            30,
            300,
            None,
        );
        let geo = insert_photo(
            &store,
            "/p/4geo.jpg",
            "/p",
            Some("2024-01-04T00:00:00"),
            0,
            0,
            40,
            400,
            Some(31.24),
        );
        let plain = insert_photo(
            &store,
            "/p/5plain.jpg",
            "/p",
            Some("2024-01-05T00:00:00"),
            0,
            0,
            50,
            500,
            None,
        );
        add_face(&store, faced, 0);
        add_face(&store, plain, 1); // 已忽略 → 不算"有人物头像"
        let all = vec![starred, faced, movie, geo, plain];

        let ids = |f: Filters| -> Vec<i64> {
            let mut v: Vec<i64> = load_query(&store, SortBy::Name, false, &f, &[])
                .unwrap()
                .into_iter()
                .map(|r| r.id)
                .collect();
            v.sort();
            v
        };
        assert_eq!(ids(Filters::default()), all, "全关 = 不过滤");
        assert!(Filters::default().is_none());

        let mut f = Filters::default();
        f.starred = true;
        assert!(!f.is_none(), "任一开关打开即非「无过滤」");
        assert_eq!(ids(f), vec![starred]);
        f = Filters::default();
        f.faces = true;
        assert_eq!(ids(f), vec![faced], "ignored=1 的人脸不应命中");
        f = Filters::default();
        f.movies = true;
        assert_eq!(ids(f), vec![movie]);
        f = Filters::default();
        f.geotagged = true;
        assert_eq!(ids(f), vec![geo]);
        // 叠加取交集
        f = Filters::default();
        f.movies = true;
        f.geotagged = true;
        assert!(ids(f).is_empty(), "过滤开关叠加 = AND 交集");
        f = Filters::default();
        f.faces = true;
        f.movies = true;
        assert!(ids(f).is_empty());
    }

    /// 搜索框文本:命中路径、标题或标签名任一;与开关过滤叠加(AND)。
    #[test]
    fn load_query_text_search() {
        let store = Store::open_mem().unwrap();
        let sea = insert_photo(
            &store,
            "/p/sea-2024.jpg",
            "/p",
            Some("2024-01-01T00:00:00"),
            0,
            0,
            10,
            100,
            None,
        );
        let titled = insert_photo(
            &store,
            "/p/DSC001.jpg",
            "/p",
            Some("2024-01-02T00:00:00"),
            0,
            0,
            20,
            200,
            None,
        );
        let tagged = insert_photo(
            &store,
            "/p/DSC002.jpg",
            "/p",
            Some("2024-01-03T00:00:00"),
            0,
            0,
            30,
            300,
            None,
        );
        insert_photo(
            &store,
            "/p/other.jpg",
            "/p",
            Some("2024-01-04T00:00:00"),
            0,
            0,
            40,
            400,
            None,
        );
        store
            .test_conn()
            .execute(
                "UPDATE photos SET caption='海边日落' WHERE id=?1",
                rusqlite::params![titled],
            )
            .unwrap();
        add_tag(&store, tagged, "海景").unwrap();

        let ids = |text: &str| -> Vec<i64> {
            let f = Filters {
                text: text.into(),
                ..Default::default()
            };
            load_query(&store, SortBy::Name, false, &f, &[])
                .unwrap()
                .into_iter()
                .map(|r| r.id)
                .collect()
        };
        assert_eq!(ids("sea"), vec![sea], "按路径片段命中");
        assert_eq!(ids("海边"), vec![titled], "按标题命中(中文)");
        assert_eq!(ids("海景"), vec![tagged], "按标签名命中");
        assert_eq!(ids("DSC0"), vec![titled, tagged], "同前缀两命中,按名称升序");
        assert!(ids("不存在的词").is_empty());
        // 通配符按字面匹配,不当 LIKE 模式(路径里真有 % 也能搜到)
        assert!(ids("%").is_empty(), "% 应转义为字面字符");
        // 文本 + 开关 = 交集
        let f = Filters {
            text: "DSC".into(),
            movies: true,
            ..Default::default()
        };
        assert!(
            load_query(&store, SortBy::Name, false, &f, &[])
                .unwrap()
                .is_empty(),
            "视频∩DSC 无"
        );
        assert!(
            Filters {
                text: "  ".into(),
                ..Default::default()
            }
            .is_none(),
            "纯空白 = 无过滤"
        );
    }

    /// 标签色筛选按选中颜色取并集,未知颜色不命中。
    #[test]
    fn tag_color_filter_uses_union_and_unknown_color_matches_nothing() {
        let store = Store::open_mem().unwrap();
        let red = insert_photo(&store, "/p/1.jpg", "/p", None, 0, 0, 1, 1, None);
        let blue = insert_photo(&store, "/p/2.jpg", "/p", None, 0, 0, 1, 1, None);
        insert_photo(&store, "/p/3.jpg", "/p", None, 0, 0, 1, 1, None);
        add_tag(&store, red, "猫").unwrap();
        add_tag(&store, blue, "海").unwrap();
        set_tag_color(&store, "猫", Some("red")).unwrap();
        set_tag_color(&store, "海", Some("blue")).unwrap();
        let ids = |colors: &[&str]| -> Vec<i64> {
            let filters = Filters {
                tag_colors: colors.iter().map(|c| (*c).to_string()).collect(),
                ..Default::default()
            };
            load_query(&store, SortBy::Name, false, &filters, &[])
                .unwrap()
                .into_iter()
                .map(|r| r.id)
                .collect()
        };
        assert_eq!(ids(&["red"]), [red]);
        assert_eq!(ids(&["red", "blue"]), [red, blue]);
        assert!(ids(&["nosuch"]).is_empty());
    }

    /// 标签色设置独立保存并忽略空槽。
    #[test]
    fn tag_color_setting_roundtrip_drops_empty_slots() {
        let mut filters = Filters::default();
        assert_eq!(filters.colors_as_setting(), "");
        filters.tag_colors = vec!["red".into(), "green".into()];
        assert_eq!(filters.colors_as_setting(), "red,green");
        assert_eq!(
            Filters::colors_from_setting(&filters.colors_as_setting()),
            filters.tag_colors
        );
        assert_eq!(
            Filters::colors_from_setting("red,,green"),
            vec!["red".to_string(), "green".to_string()]
        );
        assert!(Filters::colors_from_setting("").is_empty());
        assert!(!filters.is_none());
    }

    /// 标签色与文本组合筛选时,色名仍按参数绑定。
    #[test]
    fn tag_color_filter_binds_values_with_text_search() {
        let store = Store::open_mem().unwrap();
        let id = insert_photo(&store, "/p/one.jpg", "/p", None, 0, 0, 1, 1, None);
        add_tag(&store, id, "odd").unwrap();
        set_tag_color(&store, "odd", Some("red'%")).unwrap();
        let filters = Filters {
            text: "one".into(),
            tag_colors: vec!["red'%".into()],
            ..Default::default()
        };
        let ids: Vec<i64> = load_query(&store, SortBy::Name, false, &filters, &[])
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(ids, [id]);
    }

    /// 快捷标签序列化忽略空值并保留有效槽位。
    #[test]
    fn quick_tags_roundtrip_and_drop_empty_slots() {
        let v = parse_quick_tags("F1:猫|F2:海边|:漏了键|F3:|F4:文档");
        assert_eq!(
            v.iter()
                .map(|q| (q.key.as_str(), q.tag.as_str()))
                .collect::<Vec<_>>(),
            vec![("F1", "猫"), ("F2", "海边")]
        );
        assert_eq!(serialize_quick_tags(&v), "F1:猫|F2:海边");
        assert!(parse_quick_tags("").is_empty());
    }

    /// 快捷标签检测重复键位并报告首次重复顺序。
    #[test]
    fn quick_tags_detect_duplicate_keys() {
        let v = parse_quick_tags("F1:猫|F1:狗|F2:海");
        assert_eq!(dup_keys(&v), vec!["F1"]);
    }

    /// 类型排序按扩展名分组,空值参与组内路径排序。
    #[test]
    fn sort_by_type_groups_extensions_and_handles_missing_values() {
        let store = Store::open_mem().unwrap();
        for (path, ext) in [
            ("/p/z.png", Some("png")),
            ("/p/a.jpg", Some("jpg")),
            ("/p/b.jpg", Some("jpg")),
            ("/p/y", None),
            ("/p/x", Some("")),
        ] {
            let id = insert_photo(&store, path, "/p", None, 0, 0, 1, 1, None);
            store
                .test_conn()
                .execute("UPDATE photos SET ext=?2 WHERE id=?1", rusqlite::params![id, ext])
                .unwrap();
        }
        let sort = SortBy::from_key("type").expect("类型排序应可通过设置键载入");
        let ids = |reverse: bool| -> Vec<i64> {
            load_query(&store, sort, reverse, &Filters::default(), &[])
                .unwrap()
                .into_iter()
                .map(|r| r.id)
                .collect()
        };
        assert_eq!(ids(false), [2, 3, 1, 5, 4]);
        assert_eq!(ids(true), [4, 5, 1, 3, 2]);
    }

    /// 四种排序方式 + 反向开关的方向。
    /// 「按拍摄日期」没有 EXIF 的那张按文件时间插进序列;
    /// 只有两种时间都没有的(mtime=0)恒排最后,反向也不提前。
    #[test]
    fn load_query_sorts_and_reverse() {
        let store = Store::open_mem().unwrap();
        // 路径故意混大小写,验证 NOCASE;a/B/c/d 与 taken、mtime、size 四组次序互不相同。
        insert_photo(
            &store,
            "/p/a.jpg",
            "/p",
            Some("2024-03-01T00:00:00"),
            0,
            0,
            30,
            100,
            None,
        );
        insert_photo(
            &store,
            "/p/B.jpg",
            "/p",
            Some("2024-01-01T00:00:00"),
            0,
            0,
            10,
            300,
            None,
        );
        // 没有 EXIF,但文件时间是 2024-02-01 12:00 UTC(取正午:任何时区都不会把月挪走)。
        insert_photo(
            &store,
            "/p/c.jpg",
            "/p",
            None,
            0,
            0,
            1_706_788_800_000,
            200,
            None,
        );
        // 拍摄时间与文件时间都没有。
        insert_photo(&store, "/p/d.jpg", "/p", None, 0, 0, 0, 50, None);
        let order = |sort: SortBy, reverse: bool| -> Vec<String> {
            load_query(&store, sort, reverse, &Filters::default(), &[])
                .unwrap()
                .into_iter()
                .map(|r| r.path.rsplit('/').next().unwrap().to_string())
                .collect()
        };
        // 拍摄日期:新在前;c.jpg 靠文件时间落在 2024-02,插在两张有 EXIF 的中间
        assert_eq!(order(SortBy::Date, false), ["a.jpg", "c.jpg", "B.jpg", "d.jpg"]);
        assert_eq!(
            order(SortBy::Date, true),
            ["B.jpg", "c.jpg", "a.jpg", "d.jpg"],
            "反向:旧在前,两种时间都没有的仍最后"
        );
        // 最近更改:mtime 大在前
        assert_eq!(order(SortBy::Recent, false), ["c.jpg", "a.jpg", "B.jpg", "d.jpg"]);
        assert_eq!(order(SortBy::Recent, true), ["d.jpg", "B.jpg", "a.jpg", "c.jpg"]);
        // 大小:大在前
        assert_eq!(order(SortBy::Size, false), ["B.jpg", "c.jpg", "a.jpg", "d.jpg"]);
        assert_eq!(order(SortBy::Size, true), ["d.jpg", "a.jpg", "c.jpg", "B.jpg"]);
        // 名称:NOCASE 升序
        assert_eq!(order(SortBy::Name, false), ["a.jpg", "B.jpg", "c.jpg", "d.jpg"]);
        assert_eq!(order(SortBy::Name, true), ["d.jpg", "c.jpg", "B.jpg", "a.jpg"]);
    }

    /// 文件时间落月桶:秒 / 毫秒 / 微秒三种历史单位都归到同一个月;
    /// 0(没有权威时间)不落桶,交给「未知时间」那组。
    #[test]
    fn month_from_mtime_normalizes_units() {
        // 2024-02-01T12:00:00Z
        assert_eq!(month_from_mtime(1_706_788_800), Some("2024-02".into()));
        assert_eq!(month_from_mtime(1_706_788_800_000), Some("2024-02".into()));
        assert_eq!(month_from_mtime(1_706_788_800_000_000), Some("2024-02".into()));
        assert_eq!(month_from_mtime(0), None);
        assert_eq!(month_from_mtime(-5), None);
    }

    /// 派生状态不参与排序:rich_state=0 只表示「还没轮到后台批量派生」,
    /// 照样按当前排序出现在它该在的位置,不再被恒压到末尾。
    #[test]
    fn load_query_does_not_sink_rows_by_derived_state() {
        let store = Store::open_mem().unwrap();
        // 灰格子 mtime 最大、体积最大、名字最靠前 —— 三种排序都想把它顶到第一。
        insert_photo(&store, "/cache/a.jpg", "/cache", None, 0, 0, 300, 900, None);
        insert_photo(
            &store,
            "/p/z.jpg",
            "/p",
            Some("2024-01-01T00:00:00"),
            0,
            0,
            200,
            100,
            None,
        );
        insert_photo(
            &store,
            "/p/y.jpg",
            "/p",
            Some("2024-02-01T00:00:00"),
            0,
            0,
            100,
            200,
            None,
        );
        store
            .test_conn()
            .execute("UPDATE photos SET rich_state=1 WHERE parent='/p'", [])
            .unwrap();
        let order = |sort: SortBy, reverse: bool| -> Vec<String> {
            load_query(&store, sort, reverse, &Filters::default(), &[])
                .unwrap()
                .into_iter()
                .map(|r| r.path.rsplit('/').next().unwrap().to_string())
                .collect()
        };
        // mtime 最大(300)、体积最大(900)的那张恰好是 rich_state=0;
        // 按更改 / 大小排序时它就应该排第一,不该被派生状态压到尾部。
        assert_eq!(order(SortBy::Recent, false).first().unwrap(), "a.jpg");
        assert_eq!(order(SortBy::Size, false).first().unwrap(), "a.jpg");
        assert_eq!(order(SortBy::Recent, false), ["a.jpg", "z.jpg", "y.jpg"]);
        assert_eq!(order(SortBy::Recent, true), ["y.jpg", "z.jpg", "a.jpg"]);
    }

    /// 组头分组:组序与组内序都跟随排序方式(平铺视图即按当前排序铺组)。
    /// 组头日期 = 组内最早拍摄日期(不是最新)。
    #[test]
    fn by_folder_keeps_sort_order_and_group_date() {
        let store = Store::open_mem().unwrap();
        insert_photo(
            &store,
            "/n/a.jpg",
            "/n",
            Some("2024-05-01T00:00:00"),
            0,
            0,
            30,
            100,
            None,
        );
        insert_photo(
            &store,
            "/n/b.jpg",
            "/n",
            Some("2024-01-01T00:00:00"),
            0,
            0,
            10,
            100,
            None,
        );
        insert_photo(
            &store,
            "/o/c.jpg",
            "/o",
            Some("2024-02-01T00:00:00"),
            0,
            0,
            20,
            100,
            None,
        );
        let rows = load_query(&store, SortBy::Recent, false, &Filters::default(), &[]).unwrap();
        let groups = by_folder(&rows);
        assert_eq!(
            groups.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            ["/n", "/o"],
            "组序跟随排序:/n 有最新 mtime=30"
        );
        assert_eq!(
            rows[groups[0].1[0]].path, "/n/a.jpg",
            "组内同样按 mtime 降序"
        );
        assert_eq!(rows[groups[0].1[1]].path, "/n/b.jpg");
        assert_eq!(group_date(&rows, &groups[0].1), "2024-01-01", "取组内最早");
        assert_eq!(group_date(&rows, &groups[1].1), "2024-02-01");
        // parent 为空的旧行回退到路径父目录
        insert_photo(
            &store,
            "/fb/x.jpg",
            "",
            Some("2024-06-01T00:00:00"),
            0,
            0,
            40,
            100,
            None,
        );
        let rows2 = load_query(&store, SortBy::Recent, false, &Filters::default(), &[]).unwrap();
        let g2 = by_folder(&rows2);
        assert_eq!(g2[0].0, "/fb", "parent 空 → 从 path 反推父目录");
    }

    /// 时间线分组:默认新月份在前,勾「反向排序」后旧月份在前;
    /// 没有 EXIF 的按文件时间进各自的月,两种时间都没有的(空键)两个方向都沉底。
    #[test]
    fn by_month_newest_first_with_undated_last() {
        let store = Store::open_mem().unwrap();
        insert_photo(&store, "/t/n1.jpg", "/t", Some("2026-11-20T00:00:00"), 0, 0, 1, 1, None);
        insert_photo(&store, "/t/n2.jpg", "/t", Some("2026-11-03T00:00:00"), 0, 0, 2, 1, None);
        insert_photo(&store, "/t/o1.jpg", "/t", Some("2026-10-15T00:00:00"), 0, 0, 3, 1, None);
        insert_photo(&store, "/t/d1.jpg", "/t", Some("2025-12-01T00:00:00"), 0, 0, 4, 1, None);
        // 没有 EXIF,只有文件时间:2026-10-15 与 2026-09-10(都取正午 UTC,免得时区把月挪走)。
        insert_photo(&store, "/t/f1.jpg", "/t", None, 0, 0, 1_792_065_600_000, 1, None);
        insert_photo(&store, "/t/f2.jpg", "/t", None, 0, 0, 1_789_041_600_000, 1, None);
        // 两种时间都没有。
        insert_photo(&store, "/t/none.jpg", "/t", None, 0, 0, 0, 1, None);

        let cells = |reverse: bool| -> Vec<(String, bool)> {
            let rows = load_query(&store, SortBy::Date, reverse, &Filters::default(), &[]).unwrap();
            by_month(&rows, reverse)
                .into_iter()
                .map(|(k, _, file_time)| (k, file_time))
                .collect()
        };
        assert_eq!(
            cells(false),
            [
                ("2026-11".into(), false),
                ("2026-10".into(), false),
                ("2026-09".into(), true),
                ("2025-12".into(), false),
                (String::new(), true),
            ],
            "默认倒序:新月份在前;没有 EXIF 的按文件时间进各自的月,整组都没有才标「按文件时间」"
        );
        assert_eq!(
            cells(true),
            [
                ("2025-12".into(), false),
                ("2026-09".into(), true),
                ("2026-10".into(), false),
                ("2026-11".into(), false),
                (String::new(), true),
            ],
            "反向:旧月份在前,两种时间都没有的一组仍最后"
        );

        let rows = load_query(&store, SortBy::Date, false, &Filters::default(), &[]).unwrap();
        let groups = by_month(&rows, false);
        assert_eq!(groups[0].1.len(), 2, "同月的两张归一组");
        assert_eq!(
            rows[groups[0].1[0]].path,
            "/t/n1.jpg",
            "组内保持当前排序(新在前)"
        );
        let in_group = |gi: usize, path: &str| {
            groups[gi].1.iter().any(|i| rows[*i].path == path)
        };
        assert!(in_group(1, "/t/o1.jpg") && in_group(1, "/t/f1.jpg"), "文件时间的兜底并入真实月份");
        assert_eq!(groups[1].2, false, "组里只要有一张有 EXIF,就不整组标成按文件时间");
        assert_eq!(
            groups[4].1,
            vec![rows.iter().position(|r| r.path == "/t/none.jpg").unwrap()],
            "两种时间都没有的单独一组"
        );
    }

    /// 按 id 集合取行:只装给定的 id,顺序照传入的来;库里没有的 id 跳过。
    #[test]
    fn load_rows_by_ids_takes_only_given() {
        let store = Store::open_mem().unwrap();
        let a = insert_photo(&store, "/t/a.jpg", "/t", Some("2026-11-20T00:00:00"), 0, 0, 1, 1, None);
        let b = insert_photo(&store, "/t/b.jpg", "/t", Some("2026-11-03T00:00:00"), 0, 0, 2, 1, None);
        let c = insert_photo(&store, "/t/c.jpg", "/t", Some("2026-10-15T00:00:00"), 0, 0, 3, 1, None);
        let rows = load_rows_by_ids(&store, &[c, a]).unwrap();
        assert_eq!(
            rows.iter().map(|r| r.id).collect::<Vec<i64>>(),
            vec![c, a],
            "按传入顺序返回,没点名的行不进来"
        );
        assert!(
            load_rows_by_ids(&store, &[b, 999_999]).unwrap().len() == 1,
            "库里没有的 id 跳过,不报错"
        );
        assert!(load_rows_by_ids(&store, &[]).unwrap().is_empty());
    }

    /// 目录子树取行:本目录 + 全部子孙目录;目录名里的通配符按字面量处理。
    #[test]
    fn load_dir_rows_takes_subtree() {
        let store = Store::open_mem().unwrap();
        insert_photo(&store, "/pics/a.jpg", "/pics", Some("2026-11-20T00:00:00"), 0, 0, 1, 1, None);
        insert_photo(&store, "/pics/sub/b.jpg", "/pics/sub", Some("2026-11-03T00:00:00"), 0, 0, 2, 1, None);
        insert_photo(&store, "/other/c.jpg", "/other", Some("2026-10-15T00:00:00"), 0, 0, 3, 1, None);
        let paths = |d: &str| -> Vec<String> {
            load_dir_rows(&store, d, SortBy::Date, false, &Filters::default())
                .unwrap()
                .into_iter()
                .map(|r| r.path)
                .collect()
        };
        let mut got = paths("/pics");
        got.sort();
        assert_eq!(
            got,
            vec!["/pics/a.jpg".to_string(), "/pics/sub/b.jpg".to_string()],
            "本目录与子孙目录都进来,别处的目录不进"
        );
        assert!(paths("/other").contains(&"/other/c.jpg".to_string()));
        // 目录名里的 % 是字面量,不是通配符(否则会误吞整个库)。
        insert_photo(&store, "/pct%dir/x.jpg", "/pct%dir", None, 0, 0, 4, 1, None);
        assert!(
            paths("/pct%dir").contains(&"/pct%dir/x.jpg".to_string()),
            "含百分号的目录名要能按字面量匹配到"
        );
    }

    /// 目录清单:每个目录一行(目录名 + 代表 id + 张数),不取整行。
    #[test]
    fn folder_index_lists_dirs_with_counts() {
        let store = Store::open_mem().unwrap();
        insert_photo(&store, "/pics/a.jpg", "/pics", None, 0, 0, 1, 1, None);
        insert_photo(&store, "/pics/b.jpg", "/pics", None, 0, 0, 2, 1, None);
        insert_photo(&store, "/other/c.jpg", "/other", None, 0, 0, 3, 1, None);
        let idx = folder_index(&store);
        let pics = idx.iter().find(|(d, _, _)| d == "/pics").unwrap();
        assert_eq!(pics.2, 2, "张数按目录里的行数算");
        assert!(idx.iter().any(|(d, _, _)| d == "/other"));
        let rep = pics.1;
        assert!(rep > 0);
    }

    /// 月份分块:只装已加载月份的行。名单里含空串时,两种时间都没有的
    /// 行也放进来;没有 EXIF 的行按文件时间落月,口径与 `by_month` 一致。
    #[test]
    fn load_query_month_filter() {
        let store = Store::open_mem().unwrap();
        insert_photo(&store, "/t/nov1.jpg", "/t", Some("2026-11-20T00:00:00"), 0, 0, 1, 1, None);
        insert_photo(&store, "/t/nov2.jpg", "/t", Some("2026-11-03T00:00:00"), 0, 0, 2, 1, None);
        insert_photo(&store, "/t/oct1.jpg", "/t", Some("2026-10-15T00:00:00"), 0, 0, 3, 1, None);
        insert_photo(&store, "/t/f1.jpg", "/t", None, 0, 0, 1_792_065_600_000, 1, None);
        insert_photo(&store, "/t/none.jpg", "/t", None, 0, 0, 0, 1, None);

        let paths = |keys: &[&str]| -> Vec<String> {
            let ks: Vec<String> = keys.iter().map(|s| s.to_string()).collect();
            load_query(&store, SortBy::Date, false, &Filters::default(), &ks)
                .unwrap()
                .into_iter()
                .map(|r| r.path)
                .collect()
        };
        // 只装 2026-11:两张 EXIF 在 11 月的都进来,其余都不进。
        assert_eq!(paths(&["2026-11"]), vec!["/t/nov1.jpg", "/t/nov2.jpg"]);
        // 名单含空串:无 EXIF 无文件时间的行也放进来。
        let both = paths(&["2026-11", ""]);
        assert_eq!(both.len(), 3, "空串名单把「未知时间」的行也放进来");
        assert!(both.contains(&"/t/none.jpg".to_string()));
        // 名单不含空串:「未知时间」的行不进。
        assert!(!paths(&["2026-11"]).contains(&"/t/none.jpg".to_string()));
        // 文件时间兜底落月:2026-10 那组的行能被 "2026-10" 命中。
        assert!(paths(&["2026-10"]).contains(&"/t/oct1.jpg".to_string()));
    }

    /// 首组月份:新在前取最新月,反向取最旧月;两种时间都没有的行不参与。
    #[test]
    fn first_month_key_picks_first_group() {
        let store = Store::open_mem().unwrap();
        insert_photo(&store, "/t/nov.jpg", "/t", Some("2026-11-20T00:00:00"), 0, 0, 1, 1, None);
        insert_photo(&store, "/t/oct.jpg", "/t", Some("2026-10-15T00:00:00"), 0, 0, 2, 1, None);
        insert_photo(&store, "/t/none.jpg", "/t", None, 0, 0, 0, 1, None);
        assert_eq!(
            first_month_key(&store, false).as_deref(),
            Some("2026-11"),
            "新在前:第一组是最新月份"
        );
        assert_eq!(
            first_month_key(&store, true).as_deref(),
            Some("2026-10"),
            "反向:第一组是最旧月份"
        );
    }

    /// 月份索引覆盖全库分组:分块只装部分月份时,分组头不能跟着缩水。
    #[test]
    fn month_index_covers_all_groups() {
        let store = Store::open_mem().unwrap();
        insert_photo(&store, "/t/nov1.jpg", "/t", Some("2026-11-20T00:00:00"), 0, 0, 1, 1, None);
        insert_photo(&store, "/t/nov2.jpg", "/t", Some("2026-11-03T00:00:00"), 0, 0, 2, 1, None);
        insert_photo(&store, "/t/oct.jpg", "/t", Some("2026-10-15T00:00:00"), 0, 0, 3, 1, None);
        insert_photo(&store, "/t/none.jpg", "/t", None, 0, 0, 0, 1, None);

        let all = month_index(&store, &Filters::default(), false);
        assert_eq!(
            all,
            vec![
                ("2026-11".into(), 2, false),
                ("2026-10".into(), 1, false),
                (String::new(), 1, true),
            ],
            "分组元数据走全库,含张数与时间依据"
        );
        // 分块只装 11 月时,索引依旧有 3 组 —— 其余组才能画占位等滚动补载。
        let loaded = load_query(&store, SortBy::Date, false, &Filters::default(), &["2026-11".into()]).unwrap();
        assert_eq!(loaded.len(), 2, "行只装已加载月份");
        assert_eq!(month_index(&store, &Filters::default(), false).len(), 3);
    }

    /// 组内全无 EXIF 拍摄时间 → 组头日期为空串(UI 改显示张数,不编造假日期)。
    #[test]
    fn group_date_is_empty_without_taken() {
        let store = Store::open_mem().unwrap();
        insert_photo(&store, "/x/a.jpg", "/x", None, 0, 0, 1, 1, None);
        insert_photo(&store, "/x/b.jpg", "/x", None, 0, 0, 2, 1, None);
        let rows = load_all(&store).unwrap();
        assert_eq!(group_date(&rows, &[0, 1]), "");
        assert_eq!(group_date(&rows, &[]), "");
    }

    /// 视图状态存取(重启后保持上次的排序与过滤);脏值一律回退默认,不炸启动。
    #[test]
    fn sort_and_filters_setting_roundtrip() {
        assert_eq!(SortBy::ALL.len(), 5);
        for s in SortBy::ALL {
            assert_eq!(SortBy::from_key(s.key()), Some(s));
        }
        assert_eq!(SortBy::from_key("bogus"), None);
        assert_eq!(SortBy::default(), SortBy::Date);

        let f = Filters {
            starred: true,
            faces: false,
            movies: true,
            geotagged: false,
            text: String::new(),
            tag_colors: Vec::new(),
            show_hidden: false,
        };
        assert_eq!(f.as_setting(), "1010");
        assert_eq!(Filters::from_setting(&f.as_setting()), f);
        assert_eq!(Filters::from_setting(""), Filters::default());
        assert_eq!(Filters::from_setting(" junk"), Filters::default());
        assert!(
            !Filters::from_setting("1111").is_none(),
            "全开也是「有过滤」"
        );
        // 搜索文本不进设置串:重启后开关保留、输入清空。
        let with_text = Filters {
            text: "海边".into(),
            ..f.clone()
        };
        assert_eq!(with_text.as_setting(), "1010");
        assert_eq!(Filters::from_setting("1010"), f);
    }

    /// 造一条「最近更新」候选行:`thumb_ok` 决定是否入组。
    fn insert_recent(store: &Store, path: &str, parent: &str, mtime: i64, thumb_ok: i32) -> i64 {
        let c = store.test_conn();
        c.execute(
            "INSERT INTO photos(path,parent,mtime,size,thumb_ok) VALUES(?1,?2,?3,0,?4)",
            rusqlite::params![path, parent, mtime, thumb_ok],
        )
        .unwrap();
        c.last_insert_rowid()
    }

    /// 最近更新:监听根、隐藏目录、移出的子树都在 SQL 侧命中,
    /// 不靠取回全表再在 Rust 里逐行判目录。
    ///
    /// 路径一律用反斜杠写法 —— 与库内真实数据一致,也才会走到
    /// 「分隔符按路径自身写法挑」的那一档。
    #[test]
    fn load_recent_pushes_scope_to_sql() {
        let store = Store::open_mem().unwrap();
        let in_root = insert_recent(&store, "D:\\p\\a.jpg", "D:\\p", 300, 1);
        let in_sub = insert_recent(&store, "D:\\p\\sub\\b.jpg", "D:\\p\\sub", 400, 1);
        let sibling = insert_recent(&store, "D:\\pv\\c.jpg", "D:\\pv", 500, 1);
        let no_thumb = insert_recent(&store, "D:\\p\\d.jpg", "D:\\p", 600, 0);
        // 同名更长的目录不该被 `D:\pictures` 罩住。
        let longer = insert_recent(&store, "D:\\pictures2\\g.jpg", "D:\\pictures2", 700, 1);
        store.hide_dir("D:\\p\\x").unwrap();
        let hidden = insert_recent(&store, "D:\\p\\x\\f.jpg", "D:\\p\\x", 800, 1);
        let deep_hidden = insert_recent(&store, "D:\\p\\x\\y\\z.jpg", "D:\\p\\x\\y", 900, 1);

        let roots = vec!["D:\\p".to_string(), "D:\\pictures".to_string()];
        let ids = load_recent(&store, &roots, 100).unwrap();
        // `D:\pv` 不在任何一个根里;`D:\pictures2` 也不被 `D:\pictures` 罩住。
        assert_eq!(
            ids,
            vec![in_sub, in_root],
            "整级命中:只有落在监听根里的进,没缓存的不进"
        );
        assert!(!ids.contains(&sibling), "根外的目录不进");
        assert!(!ids.contains(&no_thumb), "thumb_ok=0 不入组");
        assert!(!ids.contains(&hidden), "隐藏目录本身不进");
        assert!(!ids.contains(&deep_hidden), "隐藏目录的子目录也不进");
        assert!(!ids.contains(&longer), "同名更长的目录不被误伤");

        // roots 为空 = 还没登记任何目录,退回不限范围(隐藏目录仍排掉)。
        let all = load_recent(&store, &[], 100).unwrap();
        assert!(all.contains(&in_root) && all.contains(&sibling));
        assert!(!all.contains(&hidden) && !all.contains(&deep_hidden));

        // 用户移出过的子树:监听根罩得住也排掉。
        // 整级前缀是「目录 + 分隔符 + %」,`D:\p\sub` 下面无论多深都罩到;
        // 而 parent 正好是 `D:\p\sub` 自己那一行不归它管 —— 那归账本判定。
        let deep = insert_recent(&store, "D:\\p\\sub\\deep\\c.jpg", "D:\\p\\sub\\deep", 950, 1);
        let deeper = insert_recent(&store, "D:\\p\\sub\\deep\\x\\f.jpg", "D:\\p\\sub\\deep\\x", 970, 1);
        store
            .mark_dir_never("D:\\p\\sub", crate::db::SRC_REMOVE)
            .unwrap();
        let kept = load_recent(&store, &roots, 100).unwrap();
        assert!(!kept.contains(&deep), "移出过的子树不再进首页");
        assert!(!kept.contains(&deeper), "再深一层也罩到");
        assert!(kept.contains(&in_sub), "标到的那一层自己还在");
        assert_eq!(kept, vec![in_sub, in_root]);

        // limit 在 SQL 里生效:mtime 最新的优先。
        let top = load_recent(&store, &roots, 1).unwrap();
        assert_eq!(top, vec![in_sub], "只取前一条,仍是新在前");
    }
}
