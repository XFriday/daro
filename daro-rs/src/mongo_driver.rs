//! MongoDB 驱动（只读）：列库 / 列集合 / 分页读文档。
//!
//! 与 Flutter 版 `mongo_driver.dart` 同口径：
//! - 一条连接一个客户端，URI 里只带认证，不带默认库
//! - 集合当表看：列 = 本页文档键的并集，值按 BSON 展示
//! - 不支持 SQL 筛选，排序只接受单列；写回 / 查询页明确拒绝
//!
//! 驱动版本：用 `mongodb` 2.8.2 —— 最后一个同时支持 MongoDB 3.6(wire 6)
//! ~ 7.0(wire 21) 的官方驱动。3.x 硬编码 `DRIVER_MIN_WIRE_VERSION = 9`，
//! 连 MongoDB 4.0(wire 7) 会在握手阶段直接被拒；2.8.2 的上限是 21，
//! 既能连老库，也能连真正的 7.0。2.x 的 API 是「options 参数 + 直接返回」，
//! 与 3.x 的「builder + .run()」不同。
//!
//! 连法上补齐：
//! - 主机地址可以直接填完整 URI（`mongodb://` / `mongodb+srv://`），TLS、
//!   副本集、`authSource`、`authMechanism`、Atlas 全部由 URI 参数带；
//!   表单里的用户名 / 密码只在 URI 没写凭据时补进去；
//! - 普通主机名照旧拼 URI，认证库默认 `admin`；认证失败且表单填了库名时，
//!   再拿这个库当 `authSource` 重试一次（v7 上把用户建在业务库里很常见）；
//! - `appName=daro-rs`：服务端日志 / Atlas 监控里能认出是谁连的；
//! - `server_info` 读 `buildInfo` + `hello`，界面「测试连接」能直接显示
//!   服务端是不是 7.x。

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use mongodb::bson::{Bson, DateTime, Document, doc};
use mongodb::options::{CountOptions, FindOneOptions, FindOptions, ListCollectionsOptions};
use mongodb::results::CollectionType;
use mongodb::sync::Client;

use crate::db_types::{ColMeta, GridChanges, RowKey, SelectPage};

/// 一次取回的文档数上限。
pub const QUERY_ROW_LIMIT: usize = 5000;

/// URI 里报给服务端的客户端名（服务端日志、Atlas 监控可见）。
const APP_NAME: &str = "daro-rs";

/// 认证库默认值：老行为（与 Flutter 版一致）就是认证到 `admin`。
const DEFAULT_AUTH_SOURCE: &str = "admin";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Params {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    /// 表单里填的库名。对 MongoDB **不当默认库**用（树里本来就列全部库），
    /// 只当认证库的备选：先按 `admin` 认证，失败了再拿它试一次。
    pub auth_source: String,
}

/// 服务端版本回执：界面拿它显示「连的是不是 7.x」。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerInfo {
    /// `buildInfo.version`，例如 `7.0.14`
    pub version: String,
    /// `hello.maxWireVersion`；老服务端或没权限时是 None（MongoDB 7.0 是 21）
    pub wire_version: Option<i32>,
}

static CLIENTS: LazyLock<Mutex<HashMap<String, Client>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn percent(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 主机地址是不是一条完整 URI：给了就整条按用户的写法用，不再拼端口。
fn is_uri(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    lower.starts_with("mongodb://") || lower.starts_with("mongodb+srv://")
}

/// URI 里是否已经有这个查询参数（大小写不敏感，MongoDB 的选项名不分大小写）。
fn has_param(uri: &str, key: &str) -> bool {
    let Some((_, query)) = uri.split_once('?') else {
        return false;
    };
    query
        .split('&')
        .filter_map(|pair| pair.split('=').next())
        .any(|k| k.eq_ignore_ascii_case(key))
}

/// 往 URI 的查询串里追加一个参数；还没有 `?` 时顺带补上路径 `/`。
fn push_param(uri: &mut String, key: &str, value: &str) {
    if uri.contains('?') {
        if !uri.ends_with('?') && !uri.ends_with('&') {
            uri.push('&');
        }
    } else {
        uri.push_str("/?");
    }
    uri.push_str(key);
    uri.push('=');
    uri.push_str(value);
}

/// `user[:password]@` 段；用户名 / 密码都按 URI 规则转义（含 `@ : / ?` 的密码）。
fn credentials(p: &Params) -> String {
    let user = p.user.trim();
    if user.is_empty() {
        return String::new();
    }
    if p.password.is_empty() {
        format!("{}@", percent(user))
    } else {
        format!("{}:{}@", percent(user), percent(&p.password))
    }
}

/// 主机 → 种子串。三种写法都要认：
/// - `h1,h2`（种子列表，端口各自写在里面，不再补表单端口）
/// - `host:27017`（表单主机里顺手粘了端口，不重复拼）
/// - IPv6 字面量（必须加方括号，否则 `::1:27017` 会被当成别的东西）
fn seeds(host: &str, port: u16) -> String {
    if host.contains(',') {
        return host.to_string();
    }
    if let Some((h, tail)) = host.rsplit_once(':')
        && !h.contains(':')
        && !tail.is_empty()
        && tail.chars().all(|c| c.is_ascii_digit())
    {
        return format!("{h}:{tail}");
    }
    if host.matches(':').count() > 1 {
        return format!("[{host}]:{port}");
    }
    format!("{host}:{port}")
}

/// 普通主机名 → 一条 URI：认证库由调用方给（默认 `admin`）。
fn compose_uri(p: &Params, auth_source: &str) -> String {
    let host = p.host.trim();
    let port = if p.port == 0 { 27017 } else { p.port };
    let mut uri = format!("mongodb://{}{}", credentials(p), seeds(host, port));
    push_param(&mut uri, "authSource", &percent(auth_source));
    push_param(&mut uri, "appName", APP_NAME);
    uri
}

/// 用户填的完整 URI → 规整后的 URI：只在缺凭据时补表单用户名 / 密码，
/// 缺 `appName` 时补上；其余参数（`tls` / `replicaSet` / `authMechanism` …）
/// 一律原样保留，别替用户改主意。
fn normalize_uri(host: &str, p: &Params) -> String {
    let split = host.find("://").map(|i| i + 3).unwrap_or(0);
    let (scheme, rest) = host.split_at(split);
    let (authority, tail) = match rest.find(['/', '?']) {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    let mut out = String::with_capacity(host.len() + 32);
    out.push_str(scheme);
    if !authority.contains('@') && !p.user.trim().is_empty() {
        out.push_str(&credentials(p));
    }
    out.push_str(authority);
    out.push_str(tail);
    if !has_param(&out, "appName") {
        push_param(&mut out, "appName", APP_NAME);
    }
    out
}

/// 这条连接要试哪些 URI：第一条是主用，后面是认证库备选。
fn candidate_uris(p: &Params) -> Result<Vec<String>, String> {
    let host = p.host.trim();
    if host.is_empty() {
        return Err("MongoDB 连接缺少主机地址".to_string());
    }
    if is_uri(host) {
        return Ok(vec![normalize_uri(host, p)]);
    }
    let mut out = vec![compose_uri(p, DEFAULT_AUTH_SOURCE)];
    let alt = p.auth_source.trim();
    let alt_is_other = !alt.is_empty() && !alt.eq_ignore_ascii_case(DEFAULT_AUTH_SOURCE);
    if alt_is_other && !p.user.trim().is_empty() {
        out.push(compose_uri(p, alt));
    }
    Ok(out)
}

/// 认证失败才换认证库重试；网络不通 / TLS 握手失败重试没有意义。
fn looks_like_auth_failure(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("authentication failed")
        || m.contains("authenticationfailed")
        || m.contains("auth failed")
}

/// 连不上时补一句 v7 部署的排错提示：这类报错十有八九是服务端要 TLS / 走副本集。
fn with_hint(msg: String) -> String {
    let m = msg.to_ascii_lowercase();
    let hintable = [
        "tls",
        "ssl",
        "handshake",
        "timed out",
        "timeout",
        "connection refused",
        "server selection",
    ]
    .iter()
    .any(|k| m.contains(k));
    if !hintable {
        return msg;
    }
    format!(
        "{msg}（MongoDB 7 部署常要求 TLS 或按副本集 / Atlas 接入：可为这条连接填完整 URI，\
         例如 mongodb://用户:密码@主机:27017/?tls=true&authSource=admin 或 mongodb+srv://…）"
    )
}

fn connect(p: &Params) -> Result<Client, String> {
    let uris = candidate_uris(p)?;
    let mut last = String::new();
    let mut tried = 0usize;
    for (ix, uri) in uris.iter().enumerate() {
        tried += 1;
        let client =
            Client::with_uri_str(uri.as_str()).map_err(|e| format!("MongoDB 连接失败：{e}"))?;
        match ping(&client) {
            Ok(()) => return Ok(client),
            Err(err) => {
                last = err;
                if ix + 1 < uris.len() && looks_like_auth_failure(&last) {
                    continue;
                }
                break;
            }
        }
    }
    let mut msg = with_hint(last);
    // 两个认证库都试过还没成：把这件事说清楚，省得用户以为只试了一次
    if tried > 1 {
        msg.push_str(&format!(
            "（认证库已按 {} 与 {} 各试一次）",
            DEFAULT_AUTH_SOURCE,
            p.auth_source.trim()
        ));
    }
    Err(msg)
}

pub fn open(conn: &str, p: &Params) -> Result<(), String> {
    let client = connect(p)?;
    // 建连是惰性的；connect 里已经跑过 ping 确认服务端可达
    CLIENTS.lock().unwrap().insert(conn.to_string(), client);
    Ok(())
}

pub fn is_open(conn: &str) -> bool {
    CLIENTS.lock().unwrap().contains_key(conn)
}

pub fn ensure(conn: &str, p: &Params) -> Result<(), String> {
    if is_open(conn) {
        return Ok(());
    }
    open(conn, p)
}

pub fn close(conn: &str) {
    CLIENTS.lock().unwrap().remove(conn);
}

pub fn probe(p: &Params) -> Result<(), String> {
    ping(&connect(p)?)
}

/// 「测试连接」用的版本探测：连上去读一次 `buildInfo` / `hello` 就走，不注册。
///
/// ping 通了就算连上；版本读不到（极端权限 / 老服务端）只让版本留空，
/// 不能因此把「能连、但读不到版本」判成连接失败。
pub fn probe_info(p: &Params) -> Result<ServerInfo, String> {
    let client = connect(p)?;
    Ok(info_of(&client).unwrap_or_default())
}

/// 已注册连接的版本探测（服务端版本 / 线协议上限）。
pub fn server_info(conn: &str, p: &Params) -> Result<ServerInfo, String> {
    info_of(&client(conn, p)?)
}

fn info_of(client: &Client) -> Result<ServerInfo, String> {
    let admin = client.database("admin");
    // 2.x 的 run_command(command, selection_criteria) 直接返回结果，没有 .run()
    let build = admin
        .run_command(doc! { "buildInfo": 1 }, None)
        .map_err(|e| format!("读取 MongoDB 版本失败：{e}"))?;
    let version = build.get_str("version").unwrap_or_default().to_string();
    // 4.0 老库不认 hello 命令（要用 isMaster）；两种都试，读不到就留空，
    // 不因此把「能连、但读不到版本」判成连接失败。
    let wire_version = admin
        .run_command(doc! { "hello": 1 }, None)
        .or_else(|_| admin.run_command(doc! { "isMaster": 1 }, None))
        .ok()
        .and_then(|reply| reply.get_i32("maxWireVersion").ok());
    Ok(ServerInfo {
        version,
        wire_version,
    })
}

fn ping(client: &Client) -> Result<(), String> {
    client
        .database("admin")
        .run_command(doc! { "ping": 1 }, None)
        .map(|_| ())
        .map_err(|e| format!("MongoDB 连接失败：{e}"))
}

fn client(conn: &str, p: &Params) -> Result<Client, String> {
    ensure(conn, p)?;
    CLIENTS
        .lock()
        .unwrap()
        .get(conn)
        .cloned()
        .ok_or_else(|| "MongoDB 连接已关闭".to_string())
}

pub fn list_databases(conn: &str, p: &Params) -> Result<Vec<String>, String> {
    let client = client(conn, p)?;
    // 2.x: list_database_names(filter, options) -> Result<Vec<String>>
    let mut names = client
        .list_database_names(None, None)
        .map_err(|e| format!("列出 MongoDB 数据库失败：{e}"))?;
    names.sort();
    Ok(names)
}

/// 一个库里的集合：表与视图分开，系统库 / system.* 不列。
///
/// `CollectionType` 是 `#[non_exhaustive]`：除 View 外（含 5.0 起的 timeseries
/// 和以后新增的类型）都按「表」列出来，不认识的类型也不会把整个列表打挂。
pub fn list_collections(
    conn: &str,
    p: &Params,
    db: &str,
    want_views: bool,
) -> Result<Vec<String>, String> {
    let client = client(conn, p)?;
    let database = client.database(db);
    let mut out = Vec::new();
    // 2.x: list_collections(filter, options) -> Cursor
    let cursor = database
        .list_collections(None, None::<ListCollectionsOptions>)
        .map_err(|e| format!("列出 MongoDB 集合失败：{e}"))?;
    for spec in cursor {
        let spec = spec.map_err(|e| format!("列出 MongoDB 集合失败：{e}"))?;
        if spec.name.starts_with("system.") {
            continue;
        }
        let is_view = matches!(spec.collection_type, CollectionType::View);
        if is_view == want_views {
            out.push(spec.name);
        }
    }
    out.sort();
    Ok(out)
}

pub fn count_docs(conn: &str, p: &Params, db: &str, coll: &str) -> Result<usize, String> {
    let client = client(conn, p)?;
    let c = client.database(db).collection::<Document>(coll);
    // 2.x: count_documents(filter, options) -> u64
    c.count_documents(doc! {}, None::<CountOptions>)
        .map(|n| n as usize)
        .map_err(|e| format!("统计 MongoDB 文档数失败：{e}"))
}

/// 集合的字段（取一条样本文档推断）：树上展开字段用；空集合返回空清单。
pub fn sample_columns(
    conn: &str,
    p: &Params,
    db: &str,
    coll: &str,
) -> Result<Vec<ColMeta>, String> {
    let client = client(conn, p)?;
    let c = client.database(db).collection::<Document>(coll);
    // 2.x: find_one(filter, options) -> Option<T>
    let doc = c
        .find_one(doc! {}, None::<FindOneOptions>)
        .map_err(|e| format!("读取 MongoDB 文档失败：{e}"))?;
    let Some(doc) = doc else {
        return Ok(Vec::new());
    };
    let numeric = |v: &Bson| {
        matches!(
            v,
            Bson::Double(_) | Bson::Int32(_) | Bson::Int64(_) | Bson::Decimal128(_)
        )
    };
    let mut cols: Vec<ColMeta> = Vec::new();
    if let Some(v) = doc.get("_id") {
        let mut m = ColMeta::new("_id", bson_type_name(v), numeric(v));
        m.writable = false;
        cols.push(m);
    }
    for (k, v) in doc.iter() {
        if k == "_id" {
            continue;
        }
        let mut m = ColMeta::new(k, bson_type_name(v), numeric(v));
        m.writable = true;
        cols.push(m);
    }
    Ok(cols)
}

/// 分页读文档：`orders` 只接受一列（与 Flutter 版同口径）。
pub fn select_docs(
    conn: &str,
    p: &Params,
    db: &str,
    coll: &str,
    where_sql: Option<&str>,
    orders: &[(String, bool)],
    offset: usize,
    limit: usize,
) -> Result<SelectPage, String> {
    if where_sql.is_some_and(|w| !w.trim().is_empty()) {
        return Err("MongoDB 集合不支持 SQL 筛选条件".to_string());
    }
    if orders.len() > 1 {
        return Err("MongoDB 集合最多按一列排序".to_string());
    }
    let client = client(conn, p)?;
    let c = client.database(db).collection::<Document>(coll);
    // 2.x 用 FindOptions（builder）代替 3.x 的 find builder；多取一条判断
    // 「后面还有没有」，否则界面上的「还有更多」永远不亮。两个分支各自
    // 完整链式，是为了避开 typed-builder setter 改变类型的问题。
    let opts = if let Some((col, asc)) = orders.first() {
        FindOptions::builder()
            .sort(doc! { col.as_str(): if *asc { 1 } else { -1 } })
            .skip(offset as u64)
            .limit(limit as i64 + 1)
            .build()
    } else {
        FindOptions::builder()
            .skip(offset as u64)
            .limit(limit as i64 + 1)
            .build()
    };
    let cursor = c
        .find(doc! {}, opts)
        .map_err(|e| format!("读取 MongoDB 文档失败：{e}"))?;
    let mut docs = Vec::new();
    let mut truncated = false;
    for doc in cursor {
        docs.push(doc.map_err(|e| format!("读取 MongoDB 文档失败：{e}"))?);
        if docs.len() > limit {
            truncated = true;
            docs.truncate(limit);
            break;
        }
    }
    // 行身份 = 文档的 `_id`（relaxed extended JSON 文本，类型可往返），
    // 写回 / 删除都靠它精确定位；没有 `_id` 的文档（不该出现）给空身份。
    let keys: Vec<RowKey> = docs
        .iter()
        .map(|d| {
            d.get("_id")
                .map(|v| vec![extjson_text(v)])
                .unwrap_or_default()
        })
        .collect();
    let mut page = docs_to_page(&docs, truncated);
    page.keys = keys;
    Ok(page)
}

// ── 写回 ────────────────────────────────────────────────────────────────────
//
// MongoDB 没有固定表结构，也没有跨文档事务（4.0 单机不支持），所以写回口径是：
// 以 `_id` 定位逐条执行，任何一条失败立刻停并报告已完成条数，不做回滚。

/// BSON → 文本：canonical extended JSON。
///
/// 必须用 canonical（不是 relaxed）：relaxed 把 Int64/Long 输出成普通数字
/// `9`，解析回来会退化成 Int32 —— 若 `_id` 是 Int64，按行身份定位就找不到
/// 文档了。canonical 会写成 `{"$numberLong":"9"}`，类型可完整往返。
fn extjson_text(v: &Bson) -> String {
    v.clone().into_canonical_extjson().to_string()
}

/// 文本 → BSON：先按扩展 JSON 解析（能认 `{"$oid":…}` / `{"$numberInt":…}` /
/// 数组 / 对象），解析不出来就当普通字符串。
fn parse_extjson(text: &str) -> Result<Bson, String> {
    let value: serde_json::Value =
        serde_json::from_str(text.trim()).map_err(|e| format!("内容不是合法 JSON：{e}"))?;
    Bson::try_from(value).map_err(|e| format!("无法还原成 BSON：{e}"))
}

/// 行身份（`_id` 的扩展 JSON 文本）→ BSON，用来精确定位文档。
fn row_id(key: &RowKey) -> Result<Bson, String> {
    let Some(text) = key.first() else {
        return Err("这一行没有 _id，无法定位文档".to_string());
    };
    parse_extjson(text)
}

/// 单元格文本 → 要写入的 BSON 值。
///
/// 有原值就按**原类型**转：改一个 int 仍写 int、日期仍写日期、数组仍写数组，
/// 不会因为走了文本输入就退化成字符串；解析不了宁可写字符串也不报错。
/// 原值不存在的字段（新增列）默认按字符串写，想要别的类型请直接填扩展 JSON
/// （如 `{"$numberInt":"7"}`）。
fn value_from_text(text: &str, hint: Option<&Bson>) -> Bson {
    let t = text.trim();
    match hint {
        Some(Bson::Int32(_)) => t
            .parse::<i32>()
            .map(Bson::Int32)
            .unwrap_or(Bson::String(t.into())),
        Some(Bson::Int64(_)) => t
            .parse::<i64>()
            .map(Bson::Int64)
            .unwrap_or(Bson::String(t.into())),
        Some(Bson::Double(_)) => t
            .parse::<f64>()
            .map(Bson::Double)
            .unwrap_or(Bson::String(t.into())),
        Some(Bson::Boolean(_)) => match t.to_ascii_lowercase().as_str() {
            "true" | "1" | "是" => Bson::Boolean(true),
            "false" | "0" | "否" => Bson::Boolean(false),
            _ => Bson::String(t.into()),
        },
        Some(Bson::DateTime(_)) => DateTime::parse_rfc3339_str(t)
            .map(Bson::DateTime)
            .unwrap_or(Bson::String(t.into())),
        // 数组 / 对象 / ObjectId / Decimal128 等：单元格里本来就是扩展 JSON，
        // 改完仍是扩展 JSON，直接还原；不是的话退回字符串。
        Some(_) => parse_extjson(t).unwrap_or(Bson::String(t.into())),
        None => Bson::String(text.to_string()),
    }
}

/// 网格工作集写回：更新 / 删除 / 插入。
pub fn apply_changes(
    conn: &str,
    p: &Params,
    db: &str,
    coll: &str,
    ch: &GridChanges<'_>,
) -> Result<String, String> {
    let client = client(conn, p)?;
    let c = client.database(db).collection::<Document>(coll);
    let mut updated = 0usize;
    let mut deleted = 0usize;
    let mut inserted = 0usize;

    for (key, cells) in ch.updates {
        let id = row_id(key)?;
        // 读一次当前文档：拿每个字段的原 BSON 类型当写回提示（行数少，代价可控）
        let cur = c
            .find_one(doc! { "_id": &id }, None::<FindOneOptions>)
            .map_err(|e| format!("读取待更新文档失败：{e}"))?;
        let mut set = Document::new();
        for (cix, text) in cells {
            let Some(meta) = ch.columns.get(*cix) else {
                continue;
            };
            if meta.name == "_id" {
                return Err("_id 是行身份，不能修改；需要换 _id 请删了重插".to_string());
            }
            if !meta.writable {
                return Err(format!("字段「{}」不可写回", meta.name));
            }
            let hint = cur.as_ref().and_then(|d| d.get(&meta.name));
            set.insert(meta.name.clone(), value_from_text(text, hint));
        }
        if set.is_empty() {
            continue;
        }
        let res = c
            .update_one(doc! { "_id": &id }, doc! { "$set": set }, None)
            .map_err(|e| format!("写回文档失败：{e}"))?;
        if res.matched_count == 0 {
            return Err("目标文档已不存在（可能被别人改过），请刷新页签".to_string());
        }
        updated += 1;
    }

    for key in ch.deletes {
        let id = row_id(key)?;
        let res = c
            .delete_one(doc! { "_id": &id }, None)
            .map_err(|e| format!("删除文档失败：{e}"))?;
        if res.deleted_count == 0 {
            return Err("目标文档已不存在（可能被别人删过），请刷新页签".to_string());
        }
        deleted += 1;
    }

    for row in ch.inserts {
        let mut doc_out = Document::new();
        for (cix, text) in row.iter().enumerate() {
            let Some(meta) = ch.columns.get(cix) else {
                continue;
            };
            // 空串 = 这一行没填这个字段；`_id` 空着交给服务端生成 ObjectId
            if text.is_empty() {
                continue;
            }
            let value = if meta.name == "_id" {
                parse_extjson(text).map_err(|e| format!("_id 填的不是合法 JSON：{e}"))?
            } else {
                value_from_text(text, None)
            };
            doc_out.insert(meta.name.clone(), value);
        }
        c.insert_one(doc_out, None)
            .map_err(|e| format!("插入文档失败：{e}"))?;
        inserted += 1;
    }

    let mut parts: Vec<String> = Vec::new();
    if updated > 0 {
        parts.push(format!("更新 {updated} 行"));
    }
    if deleted > 0 {
        parts.push(format!("删除 {deleted} 行"));
    }
    if inserted > 0 {
        parts.push(format!("插入 {inserted} 行"));
    }
    Ok(if parts.is_empty() {
        "没有需要写回的改动".to_string()
    } else {
        parts.join("，")
    })
}

/// 文档 → 网格：列取本页文档键的并集（`_id` 优先），缺键 / null 都打 `NULL`。
fn docs_to_page(docs: &[Document], truncated: bool) -> SelectPage {
    let mut names: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let push =
        |name: &str, names: &mut Vec<String>, seen: &mut std::collections::HashSet<String>| {
            if seen.insert(name.to_string()) {
                names.push(name.to_string());
            }
        };
    for d in docs {
        if d.contains_key("_id") {
            push("_id", &mut names, &mut seen);
            break;
        }
    }
    for d in docs {
        for k in d.keys() {
            push(k, &mut names, &mut seen);
        }
    }
    let columns: Vec<ColMeta> = names
        .iter()
        .map(|name| {
            let ty = docs
                .iter()
                .find_map(|d| d.get(name))
                .map(|v| {
                    let n = bson_type_name(v);
                    let numeric = matches!(
                        v,
                        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)
                    );
                    (n, numeric)
                })
                .unwrap_or(("NULL".to_string(), false));
            let mut m = ColMeta::new(name, ty.0, ty.1);
            // `_id` 是行身份，不能改；其余字段都允许编辑（MongoDB 无生成列概念）
            m.writable = name != "_id";
            m
        })
        .collect();
    let rows: Vec<Vec<String>> = docs
        .iter()
        .map(|d| {
            names
                .iter()
                .map(|n| {
                    d.get(n)
                        .map(bson_text)
                        .unwrap_or_else(|| "NULL".to_string())
                })
                .collect()
        })
        .collect();
    SelectPage {
        columns,
        rows,
        keys: Vec::new(),
        truncated,
    }
}

pub fn page_sql(
    _db: &str,
    coll: &str,
    orders: &[(String, bool)],
    limit: usize,
    offset: usize,
) -> String {
    let sort = orders
        .first()
        .map(|(c, asc)| format!("{{{}: {}}}", json_str(c), if *asc { 1 } else { -1 }))
        .unwrap_or_else(|| "{}".to_string());
    format!(
        "db.getCollection({}).find({{}}).sort({sort}).skip({offset}).limit({limit})",
        json_str(coll)
    )
}

fn json_str(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn bson_type_name(v: &Bson) -> String {
    match v {
        Bson::Double(_) => "double",
        Bson::String(_) => "string",
        Bson::Document(_) => "object",
        Bson::Array(_) => "array",
        Bson::Binary(_) => "binData",
        Bson::ObjectId(_) => "objectId",
        Bson::Boolean(_) => "bool",
        Bson::DateTime(_) => "date",
        Bson::Null => "null",
        Bson::RegularExpression(_) => "regex",
        Bson::JavaScriptCode(_) | Bson::JavaScriptCodeWithScope(_) => "javascript",
        Bson::Int32(_) => "int",
        Bson::Int64(_) => "long",
        Bson::Timestamp(_) => "timestamp",
        Bson::Decimal128(_) => "decimal",
        Bson::Symbol(_) => "symbol",
        Bson::Undefined => "undefined",
        Bson::MinKey => "minKey",
        Bson::MaxKey => "maxKey",
        Bson::DbPointer(_) => "dbPointer",
    }
    .to_string()
}

/// 单元格文本：与 Flutter 版 `cell` 的口径一致（ObjectId 十六进制、
/// 日期 ISO、文档 / 数组紧凑 JSON、二进制带长度和前缀）。
pub fn bson_text(v: &Bson) -> String {
    match v {
        Bson::Null | Bson::Undefined => "NULL".to_string(),
        Bson::String(s) => s.clone(),
        Bson::Int32(i) => i.to_string(),
        Bson::Int64(i) => i.to_string(),
        Bson::Double(f) => {
            if f.fract() == 0.0 && f.abs() < 1e15 {
                format!("{f:.0}")
            } else {
                f.to_string()
            }
        }
        Bson::Boolean(b) => b.to_string(),
        Bson::ObjectId(oid) => oid.to_hex(),
        Bson::DateTime(dt) => dt
            .try_to_rfc3339_string()
            .unwrap_or_else(|_| dt.to_string()),
        Bson::Binary(b) => {
            let hex: String = b
                .bytes
                .iter()
                .take(32)
                .map(|x| format!("{x:02X}"))
                .collect();
            format!(
                "{}B {hex}{}",
                b.bytes.len(),
                if b.bytes.len() > 32 { "…" } else { "" }
            )
        }
        Bson::Array(_) | Bson::Document(_) => v.clone().into_relaxed_extjson().to_string(),
        other => format!("{other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(host: &str, user: &str, password: &str, auth_source: &str) -> Params {
        Params {
            host: host.to_string(),
            port: 27017,
            user: user.to_string(),
            password: password.to_string(),
            auth_source: auth_source.to_string(),
        }
    }

    #[test]
    fn bson_text_renders_scalars_and_documents() {
        assert_eq!(bson_text(&Bson::Null), "NULL");
        assert_eq!(bson_text(&Bson::Int64(7)), "7");
        assert_eq!(bson_text(&Bson::Double(2.5)), "2.5");
        assert!(bson_text(&Bson::Document(doc! { "a": 1 })).contains("\"a\""));
    }

    #[test]
    fn page_sql_uses_first_sort_and_skip_limit() {
        let sql = page_sql("db", "items", &[("score".into(), false)], 20, 40);
        assert!(sql.contains(".sort({\"score\": -1})"), "{sql}");
        assert!(sql.contains(".skip(40).limit(20)"), "{sql}");
        assert!(page_sql("db", "items", &[], 10, 0).contains(".sort({})"));
    }

    #[test]
    fn plain_host_uri_carries_credentials_auth_source_and_app_name() {
        let p = params("db.example.com", "root", "p@ss:word", "");
        assert_eq!(
            candidate_uris(&p).unwrap(),
            vec![
                "mongodb://root:p%40ss%3Aword@db.example.com:27017/?authSource=admin&appName=daro-rs"
            ]
        );
    }

    #[test]
    fn anonymous_uri_still_names_the_client() {
        let p = params("127.0.0.1", "", "", "");
        assert_eq!(
            candidate_uris(&p).unwrap(),
            vec!["mongodb://127.0.0.1:27017/?authSource=admin&appName=daro-rs"]
        );
    }

    #[test]
    fn host_with_pasted_port_is_not_doubled() {
        let p = params("127.0.0.1:27018", "", "", "");
        let uri = candidate_uris(&p).unwrap().remove(0);
        assert!(uri.starts_with("mongodb://127.0.0.1:27018/?"), "{uri}");
        assert!(!uri.contains("27018:27017"), "{uri}");
    }

    #[test]
    fn ipv6_literal_gets_brackets() {
        let p = params("::1", "", "", "");
        let uri = candidate_uris(&p).unwrap().remove(0);
        assert!(uri.starts_with("mongodb://[::1]:27017/?"), "{uri}");
    }

    #[test]
    fn seed_list_keeps_its_own_ports() {
        let p = params("h1:27017,h2:27018", "", "", "");
        let uri = candidate_uris(&p).unwrap().remove(0);
        assert!(uri.starts_with("mongodb://h1:27017,h2:27018/?"), "{uri}");
    }

    #[test]
    fn form_database_is_only_a_fallback_auth_source() {
        let p = params("db.example.com", "app", "pw", "shop");
        let uris = candidate_uris(&p).unwrap();
        assert_eq!(uris.len(), 2);
        assert!(uris[0].contains("authSource=admin"), "{}", uris[0]);
        assert!(uris[1].contains("authSource=shop"), "{}", uris[1]);
    }

    #[test]
    fn fallback_is_not_tried_without_credentials() {
        let p = params("db.example.com", "", "", "shop");
        assert_eq!(candidate_uris(&p).unwrap().len(), 1);
    }

    #[test]
    fn full_uri_is_used_verbatim_and_gets_app_name() {
        let p = params(
            "mongodb+srv://cluster0.abcd.mongodb.net/?retryWrites=true&w=majority",
            "",
            "",
            "",
        );
        let uris = candidate_uris(&p).unwrap();
        assert_eq!(uris.len(), 1);
        assert!(
            uris[0].starts_with("mongodb+srv://cluster0.abcd.mongodb.net/?"),
            "{}",
            uris[0]
        );
        assert!(uris[0].contains("retryWrites=true"), "{}", uris[0]);
        assert!(uris[0].contains("appName=daro-rs"), "{}", uris[0]);
    }

    #[test]
    fn full_uri_gets_form_credentials_only_when_missing() {
        let p = params("mongodb://db.example.com:27017/?tls=true", "app", "pw", "");
        let uri = candidate_uris(&p).unwrap().remove(0);
        assert_eq!(
            uri,
            "mongodb://app:pw@db.example.com:27017/?tls=true&appName=daro-rs"
        );

        let p = params(
            "mongodb://app:pw@db.example.com:27017/?tls=true",
            "other",
            "x",
            "",
        );
        let uri = candidate_uris(&p).unwrap().remove(0);
        assert!(uri.contains("app:pw@"), "{uri}");
        assert!(!uri.contains("other"), "{uri}");
    }

    #[test]
    fn full_uri_with_app_name_is_not_duplicated() {
        let p = params("mongodb://h:27017/?appName=my-tool", "", "", "");
        let uri = candidate_uris(&p).unwrap().remove(0);
        assert_eq!(uri, "mongodb://h:27017/?appName=my-tool");
    }

    #[test]
    fn missing_host_is_reported() {
        let p = params("   ", "u", "p", "");
        assert!(candidate_uris(&p).is_err());
    }

    #[test]
    fn only_authentication_failures_trigger_the_auth_source_retry() {
        assert!(looks_like_auth_failure(
            "MongoDB 连接失败：Command failed with error 18 (AuthenticationFailed): ..."
        ));
        assert!(!looks_like_auth_failure(
            "MongoDB 连接失败：connection refused"
        ));
        assert!(!looks_like_auth_failure(
            "MongoDB 连接失败：error:0A00010B:SSL routines:tlsv1 alert unknown ca"
        ));
    }

    #[test]
    fn transport_failures_get_a_v7_hint() {
        let msg = with_hint("MongoDB 连接失败：connection refused".to_string());
        assert!(msg.contains("tls=true"), "{msg}");
        let msg = with_hint("MongoDB 连接失败：AuthenticationFailed".to_string());
        assert!(!msg.contains("tls=true"), "{msg}");
    }

    #[test]
    fn extjson_round_trips_scalars_and_object_ids() {
        for v in [
            Bson::Int32(7),
            Bson::Int64(9),
            Bson::Double(2.5),
            Bson::Boolean(true),
            Bson::String("hi".into()),
        ] {
            let text = extjson_text(&v);
            assert_eq!(parse_extjson(&text).unwrap(), v, "{text}");
        }
        let oid = Bson::ObjectId(
            mongodb::bson::oid::ObjectId::parse_str("507f1f77bcf86cd799439011").unwrap(),
        );
        let text = extjson_text(&oid);
        assert!(text.contains("$oid"), "{text}");
        assert_eq!(parse_extjson(&text).unwrap(), oid);
    }

    #[test]
    fn value_from_text_keeps_original_bson_type() {
        assert_eq!(
            value_from_text("12", Some(&Bson::Int32(1))),
            Bson::Int32(12)
        );
        assert_eq!(
            value_from_text("12", Some(&Bson::Int64(1))),
            Bson::Int64(12)
        );
        assert_eq!(
            value_from_text("2.5", Some(&Bson::Double(1.0))),
            Bson::Double(2.5)
        );
        assert_eq!(
            value_from_text("true", Some(&Bson::Boolean(false))),
            Bson::Boolean(true)
        );
        assert_eq!(
            value_from_text("abc", Some(&Bson::Int32(1))),
            Bson::String("abc".into())
        );
        assert_eq!(value_from_text("new", None), Bson::String("new".into()));
    }

    #[test]
    fn row_id_parses_extended_json_and_rejects_empty_key() {
        let id = row_id(&vec![r#"{"$oid":"507f1f77bcf86cd799439011"}"#.to_string()]).unwrap();
        assert!(matches!(id, Bson::ObjectId(_)));
        assert!(row_id(&Vec::new()).is_err());
        assert!(row_id(&vec!["not-json".to_string()]).is_err());
    }
}
