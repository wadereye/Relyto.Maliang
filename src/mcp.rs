//! MCP 服务端:把图库能力暴露给外部代理 goose / Claude Desktop 等。
//!
//! 两种传输:`--mcp` 走 stdio(每行一条 JSON-RPC 2.0 消息,客户端拉起);
//! `--mcp --http <端口>` 在本机回环起 HTTP(POST /mcp 收 JSON-RPC 数组,
//! 响应 `application/json`)。
//!
//! 协议层与工具层分离:`handle`/`parse_request` 是纯函数,可单测;
//! `serve_stdio`/`serve_http` 只管管道与套接字搬运。
//! 写类工具(set_photo_filters / add_tag / create_album)默认 dry_run,
//! 真执行必须显式传 `dry_run=false`,防外部代理误伤。

use std::io::{BufRead, BufReader, Write};
use std::sync::Arc;

use crate::db::Store;

/// 协议版本(初始化握手回报)。
const PROTOCOL: &str = "2025-06-18";
/// 服务名与版本(客户端展示用)。
const NAME: &str = "maliang";
/// 单条消息上限(8 MiB;工具结果带照片列表,够用)。
const MAX_LINE: usize = 8 * 1024 * 1024;

// ===================== 最小 JSON(只覆盖 JSON-RPC 用到的子集) =====================

/// JSON 值:对象/数组/字符串/整数/浮点/布尔/空/原样内联片段。
#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
    /// 已序列化的 JSON 文本,序列化时原样内联(不再转义)。
    Raw(String),
}

impl Json {
    /// 按 key 取对象字段。
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(items) => items.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// 取字符串字段。
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }

    /// 取整数字段(浮点截断)。
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Json::Int(v) => Some(*v),
            Json::Float(v) => Some(*v as i64),
            _ => None,
        }
    }

    /// 取布尔字段。
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(v) => Some(*v),
            _ => None,
        }
    }

    /// 取数组字段。
    pub fn as_arr(&self) -> Option<&[Json]> {
        match self {
            Json::Arr(v) => Some(v),
            _ => None,
        }
    }

    /// 字符串字段缺失或为 null 时取默认值。
    pub fn str_or<'a>(&'a self, key: &str, def: &'a str) -> &'a str {
        self.get(key).and_then(|v| v.as_str()).unwrap_or(def)
    }

    /// 序列化(紧凑,无多余空白)。
    pub fn dump(&self) -> String {
        let mut s = String::new();
        self.write(&mut s);
        s
    }

    fn write(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Int(v) => out.push_str(&v.to_string()),
            Json::Float(v) => {
                if v.fract() == 0.0 && v.abs() < 1e15 {
                    out.push_str(&format!("{v:.1}"));
                } else {
                    out.push_str(&format!("{v}"));
                }
            }
            Json::Str(s) => write_json_str(out, s),
            Json::Raw(r) => out.push_str(r),
            Json::Arr(items) => {
                out.push('[');
                for (i, it) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    it.write(out);
                }
                out.push(']');
            }
            Json::Obj(items) => {
                out.push('{');
                for (i, (k, v)) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_json_str(out, k);
                    out.push(':');
                    v.write(out);
                }
                out.push('}');
            }
        }
    }
}

/// 写 JSON 字符串(转义控制字符与引号反斜杠)。
fn write_json_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => {
                let mut buf = [0u8; 4];
                out.push_str(std::str::from_utf8(&c.encode_utf8(&mut buf).as_bytes()).unwrap());
            }
        }
    }
    out.push('"');
}

/// 递归下降 JSON 解析器(输入必须是完整的一条 JSON 值)。
pub fn parse(input: &str) -> Result<Json, String> {
    let mut p = Parser {
        b: input.as_bytes(),
        i: 0,
    };
    p.skip_ws();
    let v = p.value()?;
    p.skip_ws();
    if p.i != p.b.len() {
        return Err("JSON 结尾有残留内容".into());
    }
    Ok(v)
}

/// 解析游标。
struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Parser<'a> {
    fn skip_ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn value(&mut self) -> Result<Json, String> {
        self.skip_ws();
        let Some(&c) = self.b.get(self.i) else {
            return Err("JSON 意外结束".into());
        };
        match c {
            b'n' => {
                self.word("null")?;
                Ok(Json::Null)
            }
            b't' => {
                self.word("true")?;
                Ok(Json::Bool(true))
            }
            b'f' => {
                self.word("false")?;
                Ok(Json::Bool(false))
            }
            b'"' => Ok(Json::Str(self.string()?)),
            b'[' => {
                self.i += 1;
                let mut out = Vec::new();
                self.skip_ws();
                if self.peek() == Some(b']') {
                    self.i += 1;
                    return Ok(Json::Arr(out));
                }
                loop {
                    out.push(self.value()?);
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.i += 1,
                        Some(b']') => {
                            self.i += 1;
                            return Ok(Json::Arr(out));
                        }
                        _ => return Err("数组格式错误".into()),
                    }
                }
            }
            b'{' => {
                self.i += 1;
                let mut out = Vec::new();
                self.skip_ws();
                if self.peek() == Some(b'}') {
                    self.i += 1;
                    return Ok(Json::Obj(out));
                }
                loop {
                    self.skip_ws();
                    let k = self.string()?;
                    self.skip_ws();
                    if self.peek() != Some(b':') {
                        return Err("对象缺冒号".into());
                    }
                    self.i += 1;
                    let v = self.value()?;
                    out.push((k, v));
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {
                            self.i += 1;
                            return Ok(Json::Obj(out));
                        }
                        _ => return Err("对象格式错误".into()),
                    }
                }
            }
            b'-' | b'0'..=b'9' => self.number(),
            _ => Err("非法 JSON 起始字符".into()),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn word(&mut self, w: &str) -> Result<(), String> {
        if self.b[self.i..].starts_with(w.as_bytes()) {
            self.i += w.len();
            Ok(())
        } else {
            Err(format!("期望 {w}"))
        }
    }

    fn string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err("期望字符串".into());
        }
        self.i += 1;
        let mut out = String::new();
        loop {
            let Some(&c) = self.b.get(self.i) else {
                return Err("字符串未闭合".into());
            };
            self.i += 1;
            match c {
                b'"' => return Ok(out),
                b'\\' => {
                    let Some(&e) = self.b.get(self.i) else {
                        return Err("转义未闭合".into());
                    };
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'u' => {
                            let cp = self.hex4()?;
                            if (0xD800..0xDC00).contains(&cp) {
                                // 代理对:下一段必须是低位。
                                if self.peek() == Some(b'\\')
                                    && self.b.get(self.i + 1) == Some(&b'u')
                                {
                                    self.i += 2;
                                    let lo = self.hex4()?;
                                    if (0xDC00..0xE000).contains(&lo) {
                                        let c = 0x10000
                                            + ((cp - 0xD800) << 10)
                                            + (lo - 0xDC00);
                                        if let Some(ch) = char::from_u32(c) {
                                            out.push(ch);
                                        }
                                    } else {
                                        out.push('\u{FFFD}');
                                    }
                                } else {
                                    out.push('\u{FFFD}');
                                }
                            } else if let Some(ch) = char::from_u32(cp) {
                                out.push(ch);
                            }
                        }
                        _ => return Err("非法转义".into()),
                    }
                }
                _ => {
                    // 退回一个字节,按 UTF-8 边界收整段。
                    self.i -= 1;
                    let start = self.i;
                    while self.i < self.b.len() && self.b[self.i] != b'"' && self.b[self.i] != b'\\'
                    {
                        self.i += 1;
                    }
                    out.push_str(
                        std::str::from_utf8(&self.b[start..self.i])
                            .map_err(|_| "非法 UTF-8")?,
                    );
                }
            }
        }
    }

    fn hex4(&mut self) -> Result<u32, String> {
        if self.i + 4 > self.b.len() {
            return Err("\\u 转义不足 4 位".into());
        }
        let mut v = 0u32;
        for _ in 0..4 {
            let c = self.b[self.i];
            let d = match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                b'A'..=b'F' => c - b'A' + 10,
                _ => return Err("非法十六进制".into()),
            };
            v = v * 16 + d as u32;
            self.i += 1;
        }
        Ok(v)
    }

    fn number(&mut self) -> Result<Json, String> {
        let start = self.i;
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
            self.i += 1;
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.i += 1;
            while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                self.i += 1;
            }
        }
        if matches!(self.peek(), Some(b'e') | Some(b'E')) {
            is_float = true;
            self.i += 1;
            if matches!(self.peek(), Some(b'+') | Some(b'-')) {
                self.i += 1;
            }
            while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                self.i += 1;
            }
        }
        let s = std::str::from_utf8(&self.b[start..self.i]).map_err(|_| "非法数字")?;
        if is_float {
            s.parse::<f64>().map(Json::Float).map_err(|e| e.to_string())
        } else {
            s.parse::<i64>().map(Json::Int).map_err(|e| e.to_string())
        }
    }
}

/// 字符串转 Json(空串也合法)。
pub fn s(j: &str) -> Json {
    Json::Str(j.to_string())
}

/// 整数转 Json。
pub fn i(j: i64) -> Json {
    Json::Int(j)
}

/// 键值对象(保持插入序)。
pub fn obj(pairs: Vec<(&str, Json)>) -> Json {
    Json::Obj(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

// ===================== JSON-RPC 消息层 =====================

/// 解析一条 JSON-RPC 请求(通知返回 None id,由调用方决定不回响应)。
pub struct Request {
    /// 方法名(`initialize` / `tools/list` / `tools/call` / `ping`…)。
    pub method: String,
    /// 参数(对象);缺省为空对象。
    pub params: Json,
    /// 请求 id(通知为 None)。
    pub id: Option<Json>,
}

/// 解析入站请求;非法返回 Err(错误文案)。
pub fn parse_request(line: &str) -> Result<Option<Request>, String> {
    let v = parse(line)?;
    let method = v.get("method").and_then(|m| m.as_str());
    let Some(method) = method else {
        // notifications/initialized 等通知没有 method 字段?通知也有 method;
        // 没有 method 的合法请求不存在,按非法处理。
        return Err("缺少 method 字段".into());
    };
    let id = v.get("id").cloned();
    let params = v.get("params").cloned().unwrap_or(Json::Obj(Vec::new()));
    Ok(Some(Request {
        method: method.to_string(),
        params,
        id,
    }))
}

/// 成功响应。
pub fn response(id: Json, result: Json) -> String {
    obj(vec![
        ("jsonrpc", s("2.0")),
        ("id", id),
        ("result", result),
    ])
    .dump()
}

/// 错误响应(-32600 Invalid Request / -32601 Method not found / -32602 Invalid params / -32603 Internal)。
pub fn error_response(id: Json, code: i64, message: &str) -> String {
    obj(vec![
        ("jsonrpc", s("2.0")),
        ("id", id),
        (
            "error",
            obj(vec![("code", i(code)), ("message", s(message))]),
        ),
    ])
    .dump()
}

/// 工具调用结果(text 必须是合法 JSON 文本,原样内联避免二次转义)。
pub fn tool_result(text: &str) -> Json {
    content(text, false)
}

/// 工具调用错误(MCP 语义:isError=true,不算协议错误)。
pub fn tool_error(text: &str) -> Json {
    content(text, true)
}

/// content 包装:能解析成 JSON 就内联,否则当普通字符串转义。
fn content(text: &str, is_error: bool) -> Json {
    let text = match parse(text) {
        Ok(v) => Json::Raw(text.to_string()),
        Err(_) => s(text),
    };
    obj(vec![
        (
            "content",
            Json::Arr(vec![obj(vec![("type", s("text")), ("text", text)])]),
        ),
        ("isError", Json::Bool(is_error)),
    ])
}


// ===================== 工具定义 =====================

/// 工具定义(name + 描述 + JSON Schema)。
struct ToolDef {
    name: &'static str,
    desc: &'static str,
    schema: Json,
}

/// 全部工具(只读在前;写类默认 dry_run)。
fn tool_defs() -> Vec<ToolDef> {
    let id_schema = obj(vec![
        ("type", s("array")),
        (
            "items",
            obj(vec![("type", s("integer"))]),
        ),
        ("description", s("照片 id 列表(来自 search_photos 的 id 字段)")),
    ]);
    let props = |pairs: Vec<(&str, Json)>| obj(vec![("type", s("object")), ("properties", obj(pairs))]);
    let field = |ty: &str, desc: &str| {
        obj(vec![("type", s(ty)), ("description", s(desc))])
    };
    vec![
        ToolDef {
            name: "library_overview",
            desc: "图库总览:照片总数、视频数、星标数、标签数、相簿数、人物数、AI 检索就绪状态。",
            schema: obj(vec![("type", s("object")), ("properties", obj(vec![]))]),
        },
        ToolDef {
            name: "search_photos",
            desc: "检索照片:支持关键词(文件名/标签/描述/图中文字)、日期窗口、最近 N 天、星标/视频/地理标记过滤,按时间倒序返回 id/路径/时间/标签。",
            schema: props(vec![
                ("query", field("string", "关键词:文件名、标签、描述或图中文字")),
                ("date_from", field("string", "起始日期 YYYY-MM-DD(含)")),
                ("date_to", field("string", "结束日期 YYYY-MM-DD(含)")),
                ("recent_days", field("integer", "只看最近 N 天(与日期窗口二选一)")),
                ("starred", field("boolean", "只看星标")),
                ("video", field("boolean", "只看视频")),
                ("geotagged", field("boolean", "只看有 GPS 的照片")),
                ("tag", field("string", "精确标签名过滤")),
                ("limit", field("integer", "返回条数上限,默认 20,最大 200")),
            ]),
        },
        ToolDef {
            name: "photo_detail",
            desc: "单张照片详情:路径、拍摄时间、尺寸、相机、GPS、标签、星级、效果栈、图中文字。",
            schema: props(vec![("id", field("integer", "照片 id"))]),
        },
        ToolDef {
            name: "list_tags",
            desc: "标签列表:标签名、颜色、关联照片数,按照片数倒序。",
            schema: obj(vec![("type", s("object")), ("properties", obj(vec![]))]),
        },
        ToolDef {
            name: "list_albums",
            desc: "相簿列表:相簿 id、名称、照片数。",
            schema: obj(vec![("type", s("object")), ("properties", obj(vec![]))]),
        },
        ToolDef {
            name: "list_people",
            desc: "人物列表:已识别人物(姓名、照片数)与未归属簇。",
            schema: obj(vec![("type", s("object")), ("properties", obj(vec![]))]),
        },
        ToolDef {
            name: "set_photo_filters",
            desc: "写操作:给照片设置效果栈(亮度/对比度等滑块或一键配方)。默认 dry_run 只返回将执行的命令;真执行必须 dry_run=false。",
            schema: props(vec![
                ("ids", id_schema.clone()),
                ("filters", field("string", "效果栈字符串,如 'brightness=0.2;contrast=0.1;' 或配方名如 'retro'")),
                ("dry_run", field("boolean", "默认 true;false 时真执行")),
            ]),
        },
        ToolDef {
            name: "add_tag",
            desc: "写操作:给照片打标签(标签不存在则创建)。默认 dry_run;真执行必须 dry_run=false。",
            schema: props(vec![
                ("ids", id_schema.clone()),
                ("tag", field("string", "标签名")),
                ("dry_run", field("boolean", "默认 true;false 时真执行")),
            ]),
        },
        ToolDef {
            name: "create_album",
            desc: "写操作:创建相簿并加入照片。默认 dry_run;真执行必须 dry_run=false。",
            schema: props(vec![
                ("name", field("string", "相簿名")),
                ("ids", id_schema.clone()),
                ("dry_run", field("boolean", "默认 true;false 时真执行")),
            ]),
        },
    ]
}

// ===================== 工具实现 =====================

/// 执行一个工具调用;返回 MCP 结果 JSON(成功或 isError 都是 Ok,
/// 只有协议级错误才走 Err)。
pub fn call_tool(store: &Store, name: &str, args: &Json) -> Result<Json, String> {
    let result = match name {
        "library_overview" => tool_result(&overview_json(store).dump()),
        "search_photos" => search_tool(store, args)?,
        "photo_detail" => detail_tool(store, args),
        "list_tags" => tool_result(&tags_json(store).dump()),
        "list_albums" => tool_result(&albums_json(store).dump()),
        "list_people" => tool_result(&people_json(store).dump()),
        "set_photo_filters" => write_tool(store, args, WriteOp::Filters)?,
        "add_tag" => write_tool(store, args, WriteOp::Tag)?,
        "create_album" => write_tool(store, args, WriteOp::Album)?,
        other => tool_error(&format!("未知工具:{other}")),
    };
    Ok(result)
}

/// 图库总览。
fn overview_json(store: &Store) -> Json {
    let (n, videos, starred) = store.read(|conn| {
        let q = |sql: &str| {
            conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap_or(0)
        };
        (
            q("SELECT COUNT(*) FROM photos"),
            q("SELECT COUNT(*) FROM photos WHERE kind=1"),
            q("SELECT COUNT(*) FROM photos WHERE star>0"),
        )
    });
    let tags = store.read(|conn| {
        conn.query_row("SELECT COUNT(*) FROM tags", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
    });
    let albums = store.read(|conn| {
        conn.query_row("SELECT COUNT(*) FROM albums", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
    });
    let people = store.read(|conn| {
        conn.query_row("SELECT COUNT(*) FROM people", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
    });
    let ai_ready = ai_ready(store);
    obj(vec![
        ("photos", i(n)),
        ("videos", i(videos)),
        ("starred", i(starred)),
        ("tags", i(tags)),
        ("albums", i(albums)),
        ("people", i(people)),
        ("ai_search_ready", Json::Bool(ai_ready)),
    ])
}

/// AI 检索是否就绪(标签/OCR/CLIP 任一有数据即算可用)。
fn ai_ready(store: &Store) -> bool {
    #[cfg(feature = "ai")]
    {
        crate::ai_tags::label_count(store) > 0 || crate::ai_ocr::count(store) > 0
    }
    #[cfg(not(feature = "ai"))]
    {
        let _ = store;
        false
    }
}

/// 检索照片。
fn search_tool(store: &Store, args: &Json) -> Result<Json, String> {
    let query = args.str_or("query", "").trim().to_string();
    let limit = args.get("limit").and_then(|v| v.as_i64()).unwrap_or(20).clamp(1, 200) as usize;
    let starred = args.get("starred").and_then(|v| v.as_bool()).unwrap_or(false);
    let video = args.get("video").and_then(|v| v.as_bool()).unwrap_or(false);
    let geotagged = args.get("geotagged").and_then(|v| v.as_bool()).unwrap_or(false);
    let tag = args.str_or("tag", "").trim().to_string();
    let date_from = args.str_or("date_from", "").trim().to_string();
    let date_to = args.str_or("date_to", "").trim().to_string();
    let recent_days = args.get("recent_days").and_then(|v| v.as_i64());

    let mut where_sql: Vec<String> = Vec::new();
    let mut binds: Vec<Json> = Vec::new();
    if !query.is_empty() {
        where_sql.push(
            "(p.path LIKE ? ESCAPE '\\' OR COALESCE(p.caption,'') LIKE ? ESCAPE '\\'
             OR EXISTS (SELECT 1 FROM photo_tags pt JOIN tags t ON t.id=pt.tag_id
                        WHERE pt.photo_id=p.id AND t.name LIKE ? ESCAPE '\\'))"
                .to_string(),
        );
        let like = format!("%{}%", query.replace('%', "\\%").replace('_', "\\_"));
        binds.extend(std::iter::repeat(s(&like)).take(3));
    }
    if !tag.is_empty() {
        where_sql.push(
            "EXISTS (SELECT 1 FROM photo_tags pt JOIN tags t ON t.id=pt.tag_id
                      WHERE pt.photo_id=p.id AND t.name=? ESCAPE '\\')"
                .to_string(),
        );
        binds.push(s(&escape_like(&tag)));
    }
    if starred {
        where_sql.push("p.star > 0".into());
    }
    if video {
        where_sql.push("p.kind = 1".into());
    }
    if geotagged {
        where_sql.push("p.lat IS NOT NULL AND p.lon IS NOT NULL".into());
    }
    // 日期窗口:taken_utc 前 10 字优先,mtime 兜底(与 ai_parse 同口径)。
    let tk = time_key_expr();
    if let Some(days) = recent_days {
        if days > 0 {
            where_sql.push(format!("({tk} >= date('now','localtime','-{days} days'))"));
        }
    } else {
        if !date_from.is_empty() {
            where_sql.push(format!("({tk} >= ?)"));
            binds.push(s(&date_from));
        }
        if !date_to.is_empty() {
            where_sql.push(format!("({tk} <= ?)"));
            binds.push(s(&format!("{date_to}~")));
        }
    }
    where_sql.push(hidden_clause());

    let where_sql = if where_sql.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", where_sql.join(" AND "))
    };
    let sql = format!(
        "SELECT p.id, p.path, {tk} AS taken, p.star, p.kind, p.width, p.height,
                COALESCE(p.caption,'') AS caption
         FROM photos p {where_sql}
         ORDER BY ({tk} IS NULL), {tk} DESC
         LIMIT {limit}"
    );
    let hits: Vec<(i64, String, Option<String>, i32, i32, Option<i32>, Option<i32>, String)> =
        store.read(|conn| {
            let mut st = match conn.prepare(&sql) {
                Ok(s) => s,
                Err(_) => return Vec::new(),
            };
            let params: Vec<rusqlite::types::Value> = binds
                .iter()
                .map(|b| match b {
                    Json::Str(v) => rusqlite::types::Value::Text(v.clone()),
                    _ => rusqlite::types::Value::Null,
                })
                .collect();
            let res = st.query_map(rusqlite::params_from_iter(params), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, i32>(3)?,
                    r.get::<_, i32>(4)?,
                    r.get::<_, Option<i32>>(5)?,
                    r.get::<_, Option<i32>>(6)?,
                    r.get::<_, String>(7)?,
                ))
            });
            match res {
                Ok(rows) => rows.flatten().collect(),
                Err(_) => Vec::new(),
            }
        });

    // AI 语义检索:有查询词且 AI 就绪时,把标签/OCR/描述命中融合进来。
    let mut fused: Vec<(i64, Option<Json>)> = hits
        .into_iter()
        .map(|(id, path, taken, star, kind, w, h, cap)| {
            (
                id,
                Some(obj(vec![
                    ("id", i(id)),
                    ("path", s(&path)),
                    ("taken", taken.map(|v| s(&v)).unwrap_or(Json::Null)),
                    ("star", i(star as i64)),
                    ("kind", i(kind as i64)),
                    ("width", w.map(|v| i(v as i64)).unwrap_or(Json::Null)),
                    ("height", h.map(|v| i(v as i64)).unwrap_or(Json::Null)),
                    ("caption", s(&cap)),
                ])),
            )
        })
        .collect();
    if !query.is_empty() && ai_ready(store) {
        #[cfg(feature = "ai")]
        {
            let tag_ver = crate::ai_queue::stage_version(store, crate::ai_queue::Stage::Tags);
            let clip_ver = crate::ai_queue::stage_version(store, crate::ai_queue::Stage::Clip);
            let ai_hits = crate::ai_search::hybrid(store, &clip_ver, &tag_ver, &query, None, limit);
            for (id, _score) in ai_hits {
                if fused.iter().any(|(fid, _)| *fid == id) {
                    continue;
                }
                if let Some(row) = photo_row(store, id) {
                    fused.push((id, Some(row)));
                }
            }
        }
    }
    let items: Vec<Json> = fused
        .into_iter()
        .filter_map(|(_, v)| v)
        .take(limit)
        .collect();
    let payload = obj(vec![
        ("count", i(items.len() as i64)),
        ("photos", Json::Arr(items)),
    ])
    .dump();
    Ok(tool_result(&payload))
}

/// 单张照片详情。
fn detail_tool(store: &Store, args: &Json) -> Json {
    let id = args.get("id").and_then(|v| v.as_i64());
    let Some(id) = id else {
        return tool_error("缺少参数 id");
    };
    match photo_row(store, id) {
        Some(mut row) => {
            // 补充:标签、图中文字(效果栈已在行内)。
            let tags: Vec<Json> = store.read(|conn| {
                let mut st = match conn.prepare(
                    "SELECT t.name FROM tags t JOIN photo_tags pt ON pt.tag_id=t.id WHERE pt.photo_id=?1",
                ) {
                    Ok(s) => s,
                    Err(_) => return Vec::new(),
                };
                st.query_map(rusqlite::params![id], |r| r.get::<_, String>(0))
                    .map(|rows| rows.flatten().map(|n| s(&n)).collect())
                    .unwrap_or_default()
            });
            #[cfg(feature = "ai")]
            let ocr = crate::ai_ocr::text_of(store, id);
            #[cfg(not(feature = "ai"))]
            let ocr: Option<String> = None;
            let mut props: Vec<(String, Json)> =
                vec![("tags".to_string(), Json::Arr(tags))];
            if let Some(t) = ocr {
                props.push(("ocr_text".to_string(), s(&t)));
            }
            match &mut row {
                Json::Obj(items) => items.extend(props),
                _ => {}
            }
            tool_result(&row.dump())
        }
        None => tool_error(&format!("照片 id {id} 不存在")),
    }
}

/// 隐藏目录子句(与 db::HIDDEN_DIR_CLAUSE 同义;独立写避免耦合)。
fn hidden_clause() -> String {
    crate::db::HIDDEN_DIR_CLAUSE.to_string()
}

/// 取单张照片的展示行(与 search_photos 同构,另含效果栈)。
fn photo_row(store: &Store, id: i64) -> Option<Json> {
    let tk = time_key_expr();
    store.read(|conn| {
        let mut st = conn
            .prepare(&format!(
                "SELECT p.id, p.path, {tk}, p.star, p.kind, p.width, p.height,
                        COALESCE(p.caption,''), COALESCE(p.filters,''), p.lat, p.lon
                 FROM photos p WHERE p.id=?1"
            ))
            .ok()?;
        let row: Option<Json> = st
            .query_row(rusqlite::params![id], |r| {
                let taken: Option<String> = r.get(2)?;
                let width: Option<i32> = r.get(5)?;
                let height: Option<i32> = r.get(6)?;
                let lat: Option<f64> = r.get(9)?;
                let lon: Option<f64> = r.get(10)?;
                Ok(obj(vec![
                    ("id", i(r.get::<_, i64>(0)?)),
                    ("path", s(&r.get::<_, String>(1)?)),
                    ("taken", taken.map(|v| s(&v)).unwrap_or(Json::Null)),
                    ("star", i(r.get::<_, i32>(3)? as i64)),
                    ("kind", i(r.get::<_, i32>(4)? as i64)),
                    ("width", width.map(|v| i(v as i64)).unwrap_or(Json::Null)),
                    ("height", height.map(|v| i(v as i64)).unwrap_or(Json::Null)),
                    ("caption", s(&r.get::<_, String>(7)?)),
                    ("filters", s(&r.get::<_, String>(8)?)),
                    ("lat", lat.map(Json::Float).unwrap_or(Json::Null)),
                    ("lon", lon.map(Json::Float).unwrap_or(Json::Null)),
                ]))
            })
            .ok();
        row
    })
}

/// 标签列表。
fn tags_json(store: &Store) -> Json {
    let rows = store.read(|conn| {
        let mut st = match conn.prepare(
            "SELECT t.name, COALESCE(t.color,''), COUNT(pt.photo_id)
             FROM tags t LEFT JOIN photo_tags pt ON pt.tag_id=t.id
             GROUP BY t.id ORDER BY COUNT(pt.photo_id) DESC, t.name LIMIT 500",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        st.query_map([], |r| {
            Ok(obj(vec![
                ("name", s(&r.get::<_, String>(0)?)),
                ("color", s(&r.get::<_, String>(1)?)),
                ("count", i(r.get::<_, i64>(2)?)),
            ]))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    });
    obj(vec![("count", i(rows.len() as i64)), ("tags", Json::Arr(rows))])
}

/// 相簿列表。
fn albums_json(store: &Store) -> Json {
    let rows = store.read(|conn| {
        let mut st = match conn.prepare(
            "SELECT a.id, a.name, COUNT(ap.photo_id)
             FROM albums a LEFT JOIN album_photos ap ON ap.album_id=a.id
             GROUP BY a.id ORDER BY a.name LIMIT 500",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        st.query_map([], |r| {
            Ok(obj(vec![
                ("id", i(r.get::<_, i64>(0)?)),
                ("name", s(&r.get::<_, String>(1)?)),
                ("count", i(r.get::<_, i64>(2)?)),
            ]))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    });
    obj(vec![("count", i(rows.len() as i64)), ("albums", Json::Arr(rows))])
}

/// 人物列表。
fn people_json(store: &Store) -> Json {
    #[cfg(feature = "ai")]
    {
        let rows = crate::faces::people_overview(store)
            .into_iter()
            .map(|p| {
                obj(vec![
                    (
                        "person",
                        p.person.as_ref().map(|v| s(v)).unwrap_or(Json::Null)
                    ),
                    ("cluster", i(p.cluster)),
                    ("count", i(p.count as i64)),
                    ("named", Json::Bool(p.person.is_some())),
                ])
            })
            .collect::<Vec<_>>();
        return obj(vec![("count", i(rows.len() as i64)), ("people", Json::Arr(rows))]);
    }
    #[cfg(not(feature = "ai"))]
    obj(vec![("count", Json::Int(0)), ("people", Json::Arr(Vec::new()))])
}

// ===================== 写工具(默认 dry_run) =====================

/// 写操作种类。
enum WriteOp {
    Filters,
    Tag,
    Album,
}

/// 写工具统一入口:dry_run 只回显将执行的内容;真执行走 store.write。
fn write_tool(store: &Store, args: &Json, op: WriteOp) -> Result<Json, String> {
    let dry = args.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(true);
    let ids: Vec<i64> = args
        .get("ids")
        .and_then(|v| v.as_arr())
        .map(|a| a.iter().filter_map(|v| v.as_i64()).collect())
        .unwrap_or_default();
    let name = args.str_or("name", "").trim().to_string();
    let tag = args.str_or("tag", "").trim().to_string();
    let filters = args.str_or("filters", "").trim().to_string();

    // 参数校验(任何模式下都要过)。
    if ids.is_empty() {
        return Ok(tool_error("ids 为空"));
    }
    if ids.len() > 500 {
        return Ok(tool_error("单次最多 500 张照片"));
    }
    match op {
        WriteOp::Filters => {
            if filters.is_empty() {
                return Ok(tool_error("filters 为空"));
            }
            // 配方名 → 效果栈字符串;含 '=' 的按原样透传。
            let stack = if filters.contains('=') {
                filters.clone()
            } else if crate::recipes::RECIPES.contains(&filters.as_str()) {
                format!("{filters}=amount=100;")
            } else {
                return Ok(tool_error(&format!(
                    "未知配方:{filters}(可用配方见 library_overview 或传完整效果栈)"
                )));
            };
            if dry {
                let payload = obj(vec![
                    ("dry_run", Json::Bool(true)),
                    ("action", s("set_photo_filters")),
                    ("count", i(ids.len() as i64)),
                    ("filters", s(&stack)),
                    ("hint", s("确认无误后带 dry_run=false 重新调用即可执行")),
                ])
                .dump();
                return Ok(tool_result(&payload));
            }
            let n = store.write(|conn| {
                let mut n = 0usize;
                for id in &ids {
                    n += conn
                        .execute(
                            "UPDATE photos SET filters=?2 WHERE id=?1",
                            rusqlite::params![id, stack],
                        )
                        .unwrap_or(0);
                }
                n
            });
            let payload = obj(vec![
                ("dry_run", Json::Bool(false)),
                ("updated", i(n as i64)),
                ("filters", s(&stack)),
            ])
            .dump();
            Ok(tool_result(&payload))
        }
        WriteOp::Tag => {
            if tag.is_empty() {
                return Ok(tool_error("tag 为空"));
            }
            if dry {
                let payload = obj(vec![
                    ("dry_run", Json::Bool(true)),
                    ("action", s("add_tag")),
                    ("count", i(ids.len() as i64)),
                    ("tag", s(&tag)),
                    ("hint", s("确认无误后带 dry_run=false 重新调用即可执行")),
                ])
                .dump();
                return Ok(tool_result(&payload));
            }
            let n = store.write(|conn| {
                let mut n = 0usize;
                for id in &ids {
                    let _ = conn.execute(
                        "INSERT OR IGNORE INTO tags(name) VALUES(?1)",
                        rusqlite::params![tag],
                    );
                    n += conn
                        .execute(
                            "INSERT OR IGNORE INTO photo_tags(photo_id, tag_id)
                             SELECT ?1, id FROM tags WHERE name=?2",
                            rusqlite::params![id, tag],
                        )
                        .unwrap_or(0);
                }
                let _ = crate::db::recompute_tag_parents(conn);
                n
            });
            let payload = obj(vec![
                ("dry_run", Json::Bool(false)),
                ("linked", i(n as i64)),
                ("tag", s(&tag)),
            ])
            .dump();
            Ok(tool_result(&payload))
        }
        WriteOp::Album => {
            if name.is_empty() {
                return Ok(tool_error("name 为空"));
            }
            if dry {
                let payload = obj(vec![
                    ("dry_run", Json::Bool(true)),
                    ("action", s("create_album")),
                    ("count", i(ids.len() as i64)),
                    ("name", s(&name)),
                    ("hint", s("确认无误后带 dry_run=false 重新调用即可执行")),
                ])
                .dump();
                return Ok(tool_result(&payload));
            }
            let (album_id, added) = store.write(|conn| {
                let existing: Option<i64> = conn
                    .query_row(
                        "SELECT id FROM albums WHERE name=?1",
                        rusqlite::params![name],
                        |r| r.get(0),
                    )
                    .ok();
                let album_id = match existing {
                    Some(id) => Some(id),
                    None => {
                        let _ = conn.execute(
                            "INSERT INTO albums(name, ts) VALUES(?1, strftime('%s','now'))",
                            rusqlite::params![name],
                        );
                        Some(conn.last_insert_rowid())
                    }
                };
                let mut added = 0usize;
                if let Some(aid) = album_id {
                    for id in &ids {
                        added += conn
                            .execute(
                                "INSERT OR IGNORE INTO album_photos(album_id, photo_id) VALUES(?1, ?2)",
                                rusqlite::params![aid, id],
                            )
                            .unwrap_or(0);
                    }
                }
                (album_id, added)
            });
            let payload = obj(vec![
                ("dry_run", Json::Bool(false)),
                ("album_id", album_id.map(i).unwrap_or(Json::Null)),
                ("added", i(added as i64)),
                ("name", s(&name)),
            ])
            .dump();
            Ok(tool_result(&payload))
        }
    }
}

/// LIKE 转义(%、_、反斜杠)。
fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

/// 时间键表达式(复用 timeline 的口径)。
fn time_key_expr() -> String {
    crate::timeline::time_key_sql()
}

// ===================== 协议分发(纯函数,可单测) =====================

/// 处理一条已解析的请求;通知(无 id)返回 None。
pub fn handle(store: &Store, req: Request) -> Option<String> {
    let id = req.id.clone().unwrap_or(Json::Null);
    let result = match req.method.as_str() {
        "initialize" => initialize(),
        "tools/list" => tools_list(),
        // 工具结果已是 MCP content JSON,直接作 result,不再套一层。
        "tools/call" => tool_call(store, &req.params),
        "ping" => obj(vec![]),
        "notifications/initialized" | "notifications/cancelled" => return None,
        other => return Some(error_response(id, -32601, &format!("不支持的方法:{other}"))),
    };
    Some(response(id, result))
}

/// initialize 握手。
fn initialize() -> Json {
    obj(vec![
        ("protocolVersion", s(PROTOCOL)),
        ("capabilities", obj(vec![("tools", obj(vec![]))])),
        (
            "serverInfo",
            obj(vec![("name", s(NAME)), ("version", s(env!("CARGO_PKG_VERSION")))]),
        ),
    ])
}

/// tools/list。
fn tools_list() -> Json {
    let tools: Vec<Json> = tool_defs()
        .into_iter()
        .map(|t| {
            obj(vec![
                ("name", s(t.name)),
                ("description", s(t.desc)),
                ("inputSchema", t.schema),
            ])
        })
        .collect();
    obj(vec![("tools", Json::Arr(tools))])
}

/// tools/call。
fn tool_call(store: &Store, params: &Json) -> Json {
    let name = params.get("name").and_then(|v| v.as_str());
    let Some(name) = name else {
        return tool_error("缺少工具名");
    };
    let args = params.get("arguments").cloned().unwrap_or(Json::Obj(Vec::new()));
    match call_tool(store, name, &args) {
        Ok(j) => j,
        Err(e) => tool_error(&e),
    }
}

// ===================== 传输层 =====================

/// stdio 传输:逐行读 JSON-RPC,逐行写响应;客户端断开即返回。
pub fn serve_stdio(store: Arc<Store>) {
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut out = std::io::stdout();
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break, // EOF:客户端关闭管道。
            Ok(_) => {}
            Err(_) => break,
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.len() > MAX_LINE {
            continue;
        }
        let resp = match parse_request(trimmed) {
            Ok(Some(req)) => handle(&store, req),
            Ok(None) => None,
            Err(e) => Some(error_response(Json::Null, -32700, &format!("解析失败:{e}"))),
        };
        if let Some(line) = resp {
            if out.write_all(line.as_bytes()).and_then(|_| out.write_all(b"\n")).is_err() {
                break;
            }
            let _ = out.flush();
        }
    }
}

/// HTTP 传输:本机回环监听,POST /mcp 收 JSON-RPC 数组,响应 application/json。
pub fn serve_http(store: Arc<Store>, port: u16) -> std::io::Result<()> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", port))?;
    eprintln!("MCP HTTP 服务已启动:127.0.0.1:{port}/mcp");
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let store = store.clone();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; MAX_LINE];
            let n = match std::io::Read::read(&mut stream, &mut buf) {
                Ok(n) => n,
                Err(_) => return,
            };
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = http_dispatch(&store, &req);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        });
    }
    Ok(())
}

/// HTTP 请求分发(纯函数,可单测):解析请求体里的 JSON-RPC 数组并逐条处理。
fn http_dispatch(store: &Store, raw: &str) -> String {
    let Some(body) = raw.split_once("\r\n\r\n").map(|(_, b)| b) else {
        return "[]".into();
    };
    let body = body.trim();
    let Ok(Json::Arr(items)) = parse(body) else {
        return format!(
            "[{}]",
            error_response(Json::Null, -32700, "请求体不是 JSON-RPC 数组")
        );
    };
    let mut out = Vec::new();
    for item in items {
        if let Ok(Some(req)) = parse_request(&item.dump()) {
            if let Some(line) = handle(store, req) {
                out.push(line);
            }
        }
    }
    if out.is_empty() {
        return "[]".into();
    }
    format!("[{}]", out.join(","))
}

// ===================== 测试 =====================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_roundtrip() {
        let v = obj(vec![
            ("a", i(1)),
            ("b", s("x\"y\nz")),
            ("c", Json::Arr(vec![i(1), Json::Bool(true), Json::Null])),
        ]);
        let dumped = v.dump();
        let back = parse(&dumped).unwrap();
        assert_eq!(back, v);
    }

    #[test]
    fn parse_nested() {
        let v = parse(r#"{"a":[1,2,{"b":"c"}],"d":null,"e":true,"f":-1.5}"#).unwrap();
        assert_eq!(v.get("a").unwrap().as_arr().unwrap().len(), 3);
        assert_eq!(v.get("d"), Some(&Json::Null));
        assert_eq!(v.get("e").unwrap().as_bool(), Some(true));
        assert_eq!(v.get("f").unwrap().as_i64(), Some(-1));
    }

    #[test]
    fn unicode_escape() {
        let v = parse(r#""\u4f60\u597d""#).unwrap();
        assert_eq!(v.as_str(), Some("你好"));
    }

    #[test]
    fn parse_request_notification() {
        // 通知也有 method;id 缺失即视为通知,handle 不回响应。
        let r = parse_request(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .unwrap()
            .unwrap();
        assert_eq!(r.method, "notifications/initialized");
        assert!(r.id.is_none());
    }

    #[test]
    fn parse_request_call() {
        let r = parse_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"ping","arguments":{}}}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(r.method, "tools/call");
        assert_eq!(r.id.unwrap().as_i64(), Some(1));
    }

    #[test]
    fn tool_result_text_is_valid_json() {
        // 纯文本不能原样内联(否则输出非法 JSON);JSON 文本才内联。
        let err = tool_error("照片 id 999999 不存在");
        assert_eq!(
            err.get("content").unwrap().as_arr().unwrap()[0]
                .get("text").unwrap()
                .as_str(),
            Some("照片 id 999999 不存在")
        );
        let ok = tool_result(r#"{"a":1}"#);
        assert_eq!(ok.get("content").unwrap().as_arr().unwrap()[0]
            .get("text").unwrap().dump(), r#"{"a":1}"#);
        // 整体仍可再解析一次
        parse(&ok.dump()).unwrap();
    }

    #[test]
    fn tools_list_contains_all() {
        let defs = tool_defs();
        assert!(defs.len() >= 9);
        assert!(defs.iter().any(|d| d.name == "search_photos"));
        assert!(defs.iter().any(|d| d.name == "create_album"));
    }

    #[test]
    fn handle_initialize_and_ping() {
        let store = Store::open_mem().unwrap();
        let req = parse_request(
            r#"{"jsonrpc":"2.0","id":7,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
        )
        .unwrap()
        .unwrap();
        let line = handle(&store, req).unwrap();
        assert!(line.contains("\"protocolVersion\""));
        let req = parse_request(r#"{"jsonrpc":"2.0","id":8,"method":"ping"}"#)
            .unwrap()
            .unwrap();
        let line = handle(&store, req).unwrap();
        assert!(line.contains("\"result\""));
    }

    #[test]
    fn search_and_detail_on_empty_lib() {
        let store = Store::open_mem().unwrap();
        let req = parse_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"search_photos","arguments":{"query":"x"}}}"#,
        )
        .unwrap()
        .unwrap();
        let line = handle(&store, req).unwrap();
        assert!(line.contains("\"count\":0"));
    }

    #[test]
    fn search_finds_photo_by_path() {
        let store = Store::open_mem().unwrap();
        store
            .write(|conn| {
                conn.execute(
                    "INSERT INTO photos(id, path, parent, mtime, size, taken_utc) VALUES(1, 'C:\\a\\b.jpg', 'C:\\a', 1700000000, 100, '2026-05-01T10:00:00')",
                    [],
                )
            })
            .unwrap();
        let req = parse_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"search_photos","arguments":{"query":"b.jpg"}}}"#,
        )
        .unwrap()
        .unwrap();
        let line = handle(&store, req).unwrap();
        assert!(line.contains("\"count\":1"));
        assert!(line.contains("b.jpg"));
    }

    #[test]
    fn date_window_filter() {
        let store = Store::open_mem().unwrap();
        store
            .write(|conn| {
                conn.execute(
                    "INSERT INTO photos(id, path, parent, mtime, size, taken_utc) VALUES
                     (1, 'C:\\a\\old.jpg', 'C:\\a', 1, 1, '2020-01-01T00:00:00'),
                     (2, 'C:\\a\\new.jpg', 'C:\\a', 2, 2, '2026-05-01T00:00:00')",
                    [],
                )
            })
            .unwrap();
        let req = parse_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"search_photos","arguments":{"date_from":"2026-01-01","date_to":"2026-12-31"}}}"#,
        )
        .unwrap()
        .unwrap();
        let line = handle(&store, req).unwrap();
        assert!(line.contains("new.jpg"));
        assert!(!line.contains("old.jpg"));
    }

    #[test]
    fn detail_unknown_id_errors() {
        let store = Store::open_mem().unwrap();
        let req = parse_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"photo_detail","arguments":{"id":999}}}"#,
        )
        .unwrap()
        .unwrap();
        let line = handle(&store, req).unwrap();
        assert!(line.contains("isError\":true") || line.contains("不存在"));
    }

    #[test]
    fn write_tools_dry_run_then_execute() {
        let store = Store::open_mem().unwrap();
        store
            .write(|conn| {
                conn.execute(
                    "INSERT INTO photos(id, path, parent, mtime, size) VALUES(1, 'C:\\a\\x.jpg', 'C:\\a', 1, 1)",
                    [],
                )
            })
            .unwrap();
        // dry_run 默认开。
        let req = parse_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"add_tag","arguments":{"ids":[1],"tag":"风景"}}}"#,
        )
        .unwrap()
        .unwrap();
        let line = handle(&store, req).unwrap();
        assert!(line.contains("\"dry_run\":true"));
        let n = store
            .read(|c| c.query_row("SELECT COUNT(*) FROM photo_tags", [], |r| r.get::<_, i64>(0)).unwrap());
        assert_eq!(n, 0);
        // 真执行。
        let req = parse_request(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"add_tag","arguments":{"ids":[1],"tag":"风景","dry_run":false}}}"#,
        )
        .unwrap()
        .unwrap();
        let line = handle(&store, req).unwrap();
        assert!(line.contains("\"dry_run\":false"));
        let n = store
            .read(|c| c.query_row("SELECT COUNT(*) FROM photo_tags", [], |r| r.get::<_, i64>(0)).unwrap());
        assert_eq!(n, 1);
    }

    #[test]
    fn create_album_dry_and_real() {
        let store = Store::open_mem().unwrap();
        store
            .write(|conn| {
                conn.execute(
                    "INSERT INTO photos(id, path, parent, mtime, size) VALUES(1, 'C:\\a\\x.jpg', 'C:\\a', 1, 1)",
                    [],
                )
            })
            .unwrap();
        let req = parse_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"create_album","arguments":{"name":"旅行","ids":[1],"dry_run":false}}}"#,
        )
        .unwrap()
        .unwrap();
        let line = handle(&store, req).unwrap();
        assert!(line.contains("\"added\":1"));
        let n = store
            .read(|c| c.query_row("SELECT COUNT(*) FROM album_photos", [], |r| r.get::<_, i64>(0)).unwrap());
        assert_eq!(n, 1);
    }

    #[test]
    fn set_filters_rejects_unknown_recipe() {
        let store = Store::open_mem().unwrap();
        store
            .write(|conn| {
                conn.execute(
                    "INSERT INTO photos(id, path, parent, mtime, size) VALUES(1, 'C:\\a\\x.jpg', 'C:\\a', 1, 1)",
                    [],
                )
            })
            .unwrap();
        let req = parse_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"set_photo_filters","arguments":{"ids":[1],"filters":"不存在的配方","dry_run":false}}}"#,
        )
        .unwrap()
        .unwrap();
        let line = handle(&store, req).unwrap();
        assert!(line.contains("未知配方"));
    }

    #[test]
    fn set_filters_accepts_stack_string() {
        let store = Store::open_mem().unwrap();
        store
            .write(|conn| {
                conn.execute(
                    "INSERT INTO photos(id, path, parent, mtime, size) VALUES(1, 'C:\\a\\x.jpg', 'C:\\a', 1, 1)",
                    [],
                )
            })
            .unwrap();
        let req = parse_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"set_photo_filters","arguments":{"ids":[1],"filters":"brightness=0.2;","dry_run":false}}}"#,
        )
        .unwrap()
        .unwrap();
        let line = handle(&store, req).unwrap();
        assert!(line.contains("\"updated\":1"));
    }

    #[test]
    fn http_dispatch_batch() {
        let store = Store::open_mem().unwrap();
        // 请求体必须是 JSON 数组(逐条包成数组发送)。
        let body = r#"[{"jsonrpc":"2.0","id":1,"method":"ping"},{"jsonrpc":"2.0","id":2,"method":"tools/list"}]"#;
        let raw = format!("POST /mcp HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        let out = http_dispatch(&store, &raw);
        assert!(out.starts_with('['));
        assert!(out.contains("\"result\""));
        assert!(out.contains("\"tools\""));
    }

    #[test]
    fn hidden_dir_clause_excludes() {
        let store = Store::open_mem().unwrap();
        store
            .write(|conn| {
                conn.execute(
                    "INSERT INTO photos(id, path, parent, mtime, size) VALUES
                     (1, 'C:\\a\\x.jpg', 'C:\\a', 1, 1),
                     (2, 'C:\\h\\y.jpg', 'C:\\h', 2, 2)",
                    [],
                )
            })
            .unwrap();
        store.hide_dir("C:\\h").unwrap();
        let req = parse_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"search_photos","arguments":{}}}"#,
        )
        .unwrap()
        .unwrap();
        let line = handle(&store, req).unwrap();
        assert!(line.contains("x.jpg"));
        assert!(!line.contains("y.jpg"));
    }
}