//! An MCP server (Model Context Protocol, JSON-RPC over stdio) that lets AI
//! tools such as Claude Desktop or Claude Code use the connections saved in
//! MyDB Studio.
//!
//! Each connection has an access level ([`McpAccess`]): off, read-only (the
//! default) or read-write. Read-only connections only take statements that
//! [`advisor::is_plain_read`] accepts, and run them inside a read-only
//! transaction as a second guard. Every query is saved to the app's
//! execution records with a note, so the user can see what an AI tool ran.
//!
//! Redis connections get their own tools (`redis_*`). Read-only ones only
//! take the commands [`redis::is_read_command`] allows. On any connection,
//! commands the app would ask the user to confirm ([`redis::check_command`]:
//! `FLUSHALL`, `KEYS`, scripts …) are refused; the user can run those in
//! the app. Commands that don't return within [`REDIS_TIMEOUT`] are stopped.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mydb_core::export::json_value;
use mydb_core::records::{ExecutionRecord, RecordContext};
use mydb_core::redis::{self, KeyName, Reply};
use mydb_core::session::StatementResult;
use mydb_core::{
    ConnectionKind, ConnectionProfile, CoreError, McpAccess, RedisSession, SqlSession, Store,
    advisor,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// Protocol versions this server speaks, newest first.
const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// Note attached to records of queries an AI tool ran.
pub const RECORD_NOTE: &str = "由 AI 工具（MCP）執行";

const DEFAULT_ROWS: usize = 100;
const MAX_ROWS: usize = 1000;
/// Longer cells are cut, so one big column cannot flood the AI's context.
const MAX_CELL_CHARS: usize = 2000;
/// A Redis string value is cut after this many characters.
const MAX_VALUE_CHARS: usize = 20_000;
/// A Redis command that hasn't replied by then is stopped (`BLPOP` …).
pub const REDIS_TIMEOUT: Duration = Duration::from_secs(30);

const INSTRUCTIONS: &str = "Tools for the MySQL/MariaDB, PostgreSQL and Redis connections saved in MyDB Studio. \
Each connection lists its kind; on PostgreSQL connections \"database\" means a schema of the connected database. \
Start with list_connections; pass a connection's name or id to the other tools. \
SQL connections use list_databases, list_tables, describe_table, run_query and explain_query; \
Redis connections use redis_list_databases, redis_scan_keys, redis_get_key and redis_command. \
SQL connections marked read_only accept only SELECT, SHOW, DESCRIBE and EXPLAIN; Redis ones only read commands. \
Results are capped (max_rows, default 100); add LIMIT or aggregate instead of fetching whole tables. \
On Redis use redis_scan_keys instead of KEYS. \
Every query and command is saved in MyDB Studio's execution records.";

pub struct Server {
    store: Mutex<Store>,
    /// Open sessions by connection id, reused across calls.
    sessions: tokio::sync::Mutex<HashMap<String, SqlSession>>,
    /// Open Redis sessions by connection id.
    redis_sessions: tokio::sync::Mutex<HashMap<String, Arc<RedisSession>>>,
    /// The app data folder, to follow the app lock; see [`Server::locked`].
    lock_dir: Option<PathBuf>,
}

/// A tool failure, shown to the AI as the tool's result.
#[derive(Debug)]
struct ToolError(String);

impl From<CoreError> for ToolError {
    fn from(e: CoreError) -> Self {
        ToolError(e.to_string())
    }
}

type ToolResult = Result<Value, ToolError>;

impl Server {
    pub fn new(store: Store) -> Self {
        Self {
            store: Mutex::new(store),
            sessions: tokio::sync::Mutex::new(HashMap::new()),
            redis_sessions: tokio::sync::Mutex::new(HashMap::new()),
            lock_dir: None,
        }
    }

    /// Follows the app lock, using the app's flag files in `dir`.
    pub fn with_lock_dir(mut self, dir: PathBuf) -> Self {
        self.lock_dir = Some(dir);
        self
    }

    /// Whether to refuse every tool because of the app lock. While the app
    /// runs (holds [`mydb_core::RUNNING_FLAG`]), it says, with
    /// [`mydb_core::LOCK_FLAG`]. When it doesn't, the settings do: locked if
    /// the app asks to be unlocked on start. So a crash or force quit can't
    /// leave it open. Unreadable settings count as locked.
    fn locked(&self) -> bool {
        let Some(dir) = &self.lock_dir else {
            return false;
        };
        let Ok(settings) = self.store.lock().unwrap().get_settings() else {
            return true;
        };
        if !settings.lock_enabled() {
            return false;
        }
        if mydb_core::running::is_held(&dir.join(mydb_core::RUNNING_FLAG)) {
            dir.join(mydb_core::LOCK_FLAG).exists()
        } else {
            settings.lock_on_start
        }
    }

    /// Reads JSON-RPC messages, one per line, until `input` ends.
    pub async fn serve<R, W>(&self, input: R, mut output: W) -> std::io::Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut lines = input.lines();
        while let Some(line) = lines.next_line().await? {
            if line.trim().is_empty() {
                continue;
            }
            if let Some(reply) = self.handle_line(&line).await {
                output.write_all(reply.to_string().as_bytes()).await?;
                output.write_all(b"\n").await?;
                output.flush().await?;
            }
        }
        for (_, session) in self.sessions.lock().await.drain() {
            let any = match session {
                SqlSession::Mysql(s) => mydb_core::AnySession::Mysql(s),
                SqlSession::Postgres(s) => mydb_core::AnySession::Postgres(s),
            };
            let _ = any.close().await;
        }
        for (_, session) in self.redis_sessions.lock().await.drain() {
            if let Ok(s) = Arc::try_unwrap(session) {
                s.close().await;
            }
        }
        Ok(())
    }

    /// Handles one message; `None` for notifications, which get no reply.
    pub async fn handle_line(&self, line: &str) -> Option<Value> {
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => return Some(rpc_error(Value::Null, -32700, &format!("parse error: {e}"))),
        };
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(json!({}));
        let id = id?;
        let result = match method {
            "initialize" => Ok(initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools() })),
            "tools/call" => Ok(self.call(&params).await),
            _ => Err((-32601, format!("method not found: {method}"))),
        };
        Some(match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err((code, message)) => rpc_error(id, code, &message),
        })
    }

    async fn call(&self, params: &Value) -> Value {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let args = params.get("arguments").cloned().unwrap_or(json!({}));
        let locked = self.locked();
        let result = match name {
            _ if locked => Err(ToolError(
                "MyDB Studio is locked. Ask the user to unlock it, then try again.".into(),
            )),
            "list_connections" => self.list_connections(),
            "list_databases" => self.list_databases(&args).await,
            "list_tables" => self.list_tables(&args).await,
            "describe_table" => self.describe_table(&args).await,
            "run_query" => self.run_query(&args).await,
            "explain_query" => self.explain_query(&args).await,
            "redis_list_databases" => self.redis_list_databases(&args).await,
            "redis_scan_keys" => self.redis_scan_keys(&args).await,
            "redis_get_key" => self.redis_get_key(&args).await,
            "redis_command" => self.redis_command(&args).await,
            _ => Err(ToolError(format!("unknown tool: {name}"))),
        };
        match result {
            Ok(value) => json!({
                "content": [{ "type": "text", "text": pretty(&value) }],
                "structuredContent": value,
            }),
            Err(ToolError(message)) => json!({
                "content": [{ "type": "text", "text": message }],
                "isError": true,
            }),
        }
    }

    fn list_connections(&self) -> ToolResult {
        let list = self.store.lock().unwrap().list_connections()?;
        let connections: Vec<Value> = list
            .iter()
            .filter(|p| p.mcp_allowed())
            .map(|p| {
                json!({
                    "id": p.id,
                    "name": p.name,
                    "kind": match p.kind {
                        ConnectionKind::Postgres => "postgresql",
                        ConnectionKind::Redis => "redis",
                        ConnectionKind::Mysql => "mysql",
                    },
                    "server": p.server_label(),
                    "default_database": if p.kind == ConnectionKind::Redis {
                        Some(format!("db{}", p.redis_db))
                    } else {
                        p.database.clone()
                    },
                    "access": access_name(p.mcp),
                })
            })
            .collect();
        Ok(json!({ "connections": connections }))
    }

    async fn list_databases(&self, args: &Value) -> ToolResult {
        let (_, session) = self.open(args).await?;
        let dbs = session.list_databases().await?;
        Ok(json!({ "databases": dbs }))
    }

    async fn list_tables(&self, args: &Value) -> ToolResult {
        let (_, session) = self.open(args).await?;
        let db = self.database_arg(args, &session)?;
        let tables = session.list_tables(&db).await?;
        Ok(json!({ "database": db, "tables": tables }))
    }

    async fn describe_table(&self, args: &Value) -> ToolResult {
        let (_, session) = self.open(args).await?;
        let table = required(args, "table")?;
        let db = str_arg(args, "database").or_else(|| session.current_database());
        let ddl = session.show_create_table(db.as_deref(), &table).await?;
        Ok(json!({ "database": db, "table": table, "create_table": ddl }))
    }

    async fn run_query(&self, args: &Value) -> ToolResult {
        let (profile, session) = self.open(args).await?;
        let sql = required(args, "sql")?;
        let max_rows = args
            .get("max_rows")
            .and_then(Value::as_u64)
            .map_or(DEFAULT_ROWS, |n| (n as usize).clamp(1, MAX_ROWS));
        if let Some(db) = str_arg(args, "database") {
            session.use_database(&db).await?;
        }
        let read_only = profile.mcp == McpAccess::ReadOnly;
        if read_only {
            check_read_only(session.is_postgres(), &sql)?;
            transaction(&session, "START TRANSACTION READ ONLY").await?;
        }
        let outcome = session.execute(&sql, max_rows).await;
        if read_only {
            transaction(&session, "ROLLBACK").await?;
        }
        self.record(&profile, &session, &sql, &outcome);

        let statements: Vec<Value> = outcome.results.iter().map(statement_json).collect();
        let mut out = json!({
            "statements": statements,
            "database": session.current_database(),
        });
        if let Some(e) = &outcome.error {
            out["error"] = json!(e.to_string());
            if let Some(stmt) = &outcome.failed_statement {
                out["failed_statement"] = json!(stmt);
            }
            if let Some(advice) = advisor::error_advice(e) {
                out["advice"] = json!(advice);
            }
        }
        Ok(out)
    }

    async fn explain_query(&self, args: &Value) -> ToolResult {
        let (profile, session) = self.open(args).await?;
        let sql = required(args, "sql")?;
        let stmt = explain_target(session.is_postgres(), &sql)?;
        if let Some(db) = str_arg(args, "database") {
            session.use_database(&db).await?;
        }
        let explain = format!("EXPLAIN {stmt}");
        // EXPLAIN doesn't run the statement; on read-only connections it
        // still only takes reads, in a read-only transaction, in case the
        // server sees the statement differently.
        let read_only = profile.mcp == McpAccess::ReadOnly;
        if read_only {
            // The server refuses EXPLAIN of a change in a read-only
            // transaction anyway; say why up front.
            check_read_only(session.is_postgres(), &stmt)?;
            transaction(&session, "START TRANSACTION READ ONLY").await?;
        }
        let outcome = session.execute(&explain, MAX_ROWS).await;
        if read_only {
            transaction(&session, "ROLLBACK").await?;
        }
        self.record(&profile, &session, &explain, &outcome);
        if let Some(e) = outcome.error {
            return Err(e.into());
        }
        Ok(json!({
            "plan": outcome.results.iter().map(statement_json).collect::<Vec<_>>(),
            "findings": if session.is_postgres() { advisor::check_sql_pg(&stmt) } else { advisor::check_sql(&stmt) },
        }))
    }

    async fn redis_list_databases(&self, args: &Value) -> ToolResult {
        let (_, session) = self.open_redis(args).await?;
        let dbs = session.databases().await?;
        Ok(json!({ "databases": dbs, "current": format!("db{}", session.current_db()) }))
    }

    async fn redis_scan_keys(&self, args: &Value) -> ToolResult {
        let (_, session) = self.open_redis(args).await?;
        let db = redis_db_arg(args, &session)?;
        let pattern = str_arg(args, "pattern").unwrap_or_default();
        let cursor = str_arg(args, "cursor").unwrap_or_else(|| "0".into());
        let page = session.scan(db, &cursor, &pattern).await?;
        let done = page.cursor == "0";
        Ok(json!({
            "db": db,
            "keys": page.keys,
            "cursor": page.cursor,
            "done": done,
        }))
    }

    async fn redis_get_key(&self, args: &Value) -> ToolResult {
        let (_, session) = self.open_redis(args).await?;
        let db = redis_db_arg(args, &session)?;
        let key = KeyName {
            key: required(args, "key")?,
            binary: args.get("binary").and_then(Value::as_bool).unwrap_or(false),
        };
        let info = session.key_info(db, &key).await?;
        if info.kind == "none" {
            return Err(ToolError(format!(
                "key \"{}\" does not exist in db{db}",
                key.key
            )));
        }
        let from = str_arg(args, "from").unwrap_or_default();
        let mut page = session.read_value(db, &key, &from).await?;
        if let Some(text) = &page.text
            && text.chars().count() > MAX_VALUE_CHARS
        {
            page.text = Some(text.chars().take(MAX_VALUE_CHARS).collect());
            page.truncated = true;
        }
        for row in &mut page.rows {
            for cell in row.iter_mut() {
                *cell = clip_cell(cell);
            }
        }
        Ok(json!({ "db": db, "key": key, "info": info, "value": page }))
    }

    async fn redis_command(&self, args: &Value) -> ToolResult {
        let (profile, session) = self.open_redis(args).await?;
        let text = required(args, "command")?;
        let read_only = profile.mcp == McpAccess::ReadOnly;
        check_redis_commands(read_only, &text)?;
        if args.get("db").is_some_and(|v| !v.is_null()) {
            let db = redis_db_arg(args, &session)?;
            if db != session.current_db() {
                let outcome = session.execute(&format!("SELECT {db}")).await;
                if let Some(e) = outcome.error {
                    return Err(e.into());
                }
            }
        }
        let outcome = {
            let run = session.execute(&text);
            tokio::pin!(run);
            tokio::select! {
                o = &mut run => o,
                _ = tokio::time::sleep(REDIS_TIMEOUT) => {
                    session.cancel();
                    run.await
                }
            }
        };
        let rec = session.record(&text, &outcome);
        self.save_record(rec);

        let results: Vec<Value> = outcome
            .results
            .iter()
            .map(|r| {
                json!({
                    "command": r.command,
                    "reply": reply_json(&r.reply),
                    "duration_ms": (r.duration_ms * 10.0).round() / 10.0,
                })
            })
            .collect();
        let mut out = json!({ "results": results, "db": format!("db{}", outcome.db) });
        if let Some(e) = &outcome.error {
            out["error"] = json!(match e {
                CoreError::Cancelled => format!(
                    "stopped after {} s without a reply; blocking commands are not supported",
                    REDIS_TIMEOUT.as_secs()
                ),
                other => other.to_string(),
            });
            if let Some(c) = &outcome.failed_command {
                out["failed_command"] = json!(c);
            }
        }
        Ok(out)
    }

    /// The Redis connection named by `args.connection`, opened.
    async fn open_redis(
        &self,
        args: &Value,
    ) -> Result<(ConnectionProfile, Arc<RedisSession>), ToolError> {
        let profile = self.profile(args)?;
        if profile.kind != ConnectionKind::Redis {
            return Err(ToolError(format!(
                "\"{}\" is not a Redis connection; use run_query and the other SQL tools",
                profile.name
            )));
        }
        let mut sessions = self.redis_sessions.lock().await;
        let session = match sessions.get(&profile.id) {
            Some(s) => s.clone(),
            None => {
                let s = Arc::new(RedisSession::connect(&profile).await?);
                // Trust on first use, as for SQL connections.
                let pinned = s.profile();
                if let (Some(ssh), Some(was)) = (&pinned.ssh, &profile.ssh)
                    && was.known_host_fingerprint.is_none()
                    && ssh.known_host_fingerprint.is_some()
                {
                    self.store.lock().unwrap().save_connection(pinned)?;
                }
                sessions.insert(profile.id.clone(), s.clone());
                s
            }
        };
        Ok((profile, session))
    }

    /// The connection named by `args.connection` (name or id), if AI tools
    /// may use it, with its passwords.
    fn profile(&self, args: &Value) -> Result<ConnectionProfile, ToolError> {
        let wanted = required(args, "connection")?;
        let profile = {
            let store = self.store.lock().unwrap();
            match store
                .list_connections()?
                .into_iter()
                .find(|p| p.id == wanted || p.name.eq_ignore_ascii_case(&wanted))
            {
                // With its passwords this time.
                Some(found) => store.get_connection(&found.id)?,
                None => None,
            }
        }
        .filter(|p| p.mcp_allowed())
        .ok_or_else(|| {
            ToolError(format!(
                "no connection named \"{wanted}\" is available to AI tools; call list_connections"
            ))
        })?;
        Ok(profile)
    }

    /// The SQL connection named by `args.connection`, opened.
    async fn open(&self, args: &Value) -> Result<(ConnectionProfile, SqlSession), ToolError> {
        let profile = self.profile(args)?;
        if profile.kind == ConnectionKind::Redis {
            return Err(ToolError(format!(
                "\"{}\" is a Redis connection; use the redis_* tools",
                profile.name
            )));
        }
        let mut sessions = self.sessions.lock().await;
        let session = match sessions.get(&profile.id) {
            Some(s) => s.clone(),
            None => {
                let s = SqlSession::connect(&profile).await?;
                // Trust on first use, as the app does: remember the SSH
                // host key so a different one is refused next time.
                let pinned = s.profile();
                if let (Some(ssh), Some(was)) = (&pinned.ssh, &profile.ssh)
                    && was.known_host_fingerprint.is_none()
                    && ssh.known_host_fingerprint.is_some()
                {
                    self.store.lock().unwrap().save_connection(pinned)?;
                }
                sessions.insert(profile.id.clone(), s.clone());
                s
            }
        };
        Ok((profile, session))
    }

    fn database_arg(&self, args: &Value, session: &SqlSession) -> Result<String, ToolError> {
        str_arg(args, "database")
            .or_else(|| session.current_database())
            .ok_or_else(|| ToolError("pass database: this connection has no default".into()))
    }

    /// Saves the run in the execution records, marked as coming from MCP.
    fn record(
        &self,
        profile: &ConnectionProfile,
        session: &SqlSession,
        sql: &str,
        outcome: &mydb_core::ExecutionOutcome,
    ) {
        let mut rec = ExecutionRecord::from_outcome(
            RecordContext {
                connection_id: &profile.id,
                connection_name: &profile.name,
                server: format!("{}@{}:{}", profile.user, profile.host, profile.port),
                server_version: &session.info().server_version,
                database: session.current_database(),
            },
            sql,
            outcome,
        );
        rec.connection_kind = profile.kind;
        self.save_record(rec);
    }

    /// Saves a record, with a note that an AI tool ran it.
    fn save_record(&self, rec: ExecutionRecord) {
        let store = self.store.lock().unwrap();
        match store.insert_record(&rec) {
            Ok(id) => {
                let _ = store.set_record_note(id, RECORD_NOTE);
            }
            Err(e) => eprintln!("mydb-mcp: could not save record: {e}"),
        }
    }
}

/// The one statement to explain. Refuses more than one, anything the
/// server would run as more than one (see
/// [`advisor::has_hidden_statements`]), and `ANALYZE`, which runs it.
fn explain_target(postgres: bool, sql: &str) -> Result<String, ToolError> {
    let mut statements = split(postgres, sql);
    if statements.len() > 1 {
        return Err(ToolError("explain_query takes one statement".into()));
    }
    let stmt = statements
        .pop()
        .ok_or_else(|| ToolError("sql is empty".into()))?;
    let first = stmt.split_whitespace().next().unwrap_or("");
    // PostgreSQL also takes options in parentheses: EXPLAIN (ANALYZE) runs it.
    let options = stmt.trim_start().starts_with('(');
    if advisor::has_hidden_statements(&stmt) || first.eq_ignore_ascii_case("ANALYZE") || options {
        return Err(ToolError(
            "explain_query takes a plain statement, without `;`, executable comments or ANALYZE"
                .into(),
        ));
    }
    Ok(stmt)
}

/// Refuses anything but plain reads, statement by statement.
/// [`advisor::is_plain_read`] also refuses a statement that would run as
/// several, as one bundled with `DELIMITER` would.
fn check_read_only(postgres: bool, sql: &str) -> Result<(), ToolError> {
    let statements = split(postgres, sql);
    if statements.is_empty() {
        return Err(ToolError("sql is empty".into()));
    }
    let plain = |s: &str| {
        if postgres {
            advisor::is_plain_read_pg(s)
        } else {
            advisor::is_plain_read(s)
        }
    };
    match statements.iter().find(|s| !plain(s)) {
        Some(s) => Err(ToolError(format!(
            "this connection is read-only for AI tools; only SELECT, SHOW, DESCRIBE and EXPLAIN \
             are allowed. Refused: {}. The user can allow changes in MyDB Studio's connection \
             settings (AI 工具 → 可寫入).",
            s.lines().next().unwrap_or(s)
        ))),
        None => Ok(()),
    }
}

fn split(postgres: bool, sql: &str) -> Vec<String> {
    if postgres {
        mydb_core::split_statements_pg(sql)
    } else {
        mydb_core::split_statements(sql)
    }
}

async fn transaction(session: &SqlSession, sql: &str) -> Result<(), ToolError> {
    match session.execute(sql, 0).await.error {
        Some(e) => Err(e.into()),
        None => Ok(()),
    }
}

/// Refuses, line by line, what AI tools may not run on Redis: anything
/// but reads on read-only connections, and on every connection what the
/// app would ask the user to confirm, plus commands that take over the
/// connection or change who it is logged in as.
fn check_redis_commands(read_only: bool, text: &str) -> Result<(), ToolError> {
    let lines = redis::command_lines(text);
    if lines.is_empty() {
        return Err(ToolError("command is empty".into()));
    }
    for (index, (line, raw)) in lines.iter().enumerate() {
        let args =
            redis::split_args(raw).map_err(|e| ToolError(format!("line {}: {e}", line + 1)))?;
        let shown = redis::masked_line(&args);
        let name = redis::command::command_name(&args);
        if let Some(f) = redis::check_command(index, &args) {
            return Err(ToolError(format!(
                "refused for AI tools: {shown}. {} {} If it is really needed, ask the user to \
                 run it in MyDB Studio, which asks them to confirm first.",
                f.message, f.suggestion
            )));
        }
        let takes_over = [
            "SUBSCRIBE",
            "PSUBSCRIBE",
            "SSUBSCRIBE",
            "SYNC",
            "PSYNC",
            "AUTH",
            "HELLO",
            "QUIT",
            "RESET",
        ];
        if takes_over.contains(&name.as_str()) {
            return Err(ToolError(format!("{name} can't be used through AI tools")));
        }
        if read_only && !redis::is_read_command(&args) {
            return Err(ToolError(format!(
                "this connection is read-only for AI tools; only read commands (GET, HGETALL, \
                 SCAN, TTL, INFO …) are allowed. Refused: {shown}. The user can allow changes in \
                 MyDB Studio's connection settings (AI 工具 → 可寫入)."
            )));
        }
    }
    Ok(())
}

fn parse_db(text: &str) -> Result<u8, ToolError> {
    text.trim_start_matches("db")
        .parse::<u8>()
        .ok()
        .filter(|n| *n < redis::DATABASES)
        .ok_or_else(|| ToolError(format!("db must be 0 to {}", redis::DATABASES - 1)))
}

/// `args.db` (a number or "dbN"), else the session's current database.
fn redis_db_arg(args: &Value, session: &RedisSession) -> Result<u8, ToolError> {
    match args.get("db") {
        None | Some(Value::Null) => Ok(session.current_db()),
        Some(Value::Number(n)) => parse_db(&n.to_string()),
        Some(Value::String(s)) => parse_db(s.trim()),
        Some(_) => Err(ToolError("db must be a number".into())),
    }
}

/// A Redis reply as plain JSON, with long strings cut and at most
/// [`MAX_ROWS`] elements per array or map.
fn reply_json(reply: &Reply) -> Value {
    let cap = |n: usize| (n > MAX_ROWS).then(|| json!(format!("…（截斷，共 {n} 個）")));
    match reply {
        Reply::Nil => Value::Null,
        Reply::Integer { value } => json!(value),
        Reply::Double { value } => json!(value),
        Reply::Bool { value } => json!(value),
        Reply::Status { value } => json!(value),
        Reply::Text { value, binary } => {
            if *binary {
                clip_cell(&json!(format!("0x{value}")))
            } else {
                clip_cell(&json!(value))
            }
        }
        Reply::Error { message } => json!({ "error": message }),
        Reply::Array { items } => {
            let mut out: Vec<Value> = items.iter().take(MAX_ROWS).map(reply_json).collect();
            out.extend(cap(items.len()));
            Value::Array(out)
        }
        Reply::Map { entries } => {
            let mut out: Vec<Value> = entries
                .iter()
                .take(MAX_ROWS)
                .map(|(k, v)| json!([reply_json(k), reply_json(v)]))
                .collect();
            out.extend(cap(entries.len()));
            Value::Array(out)
        }
    }
}

fn statement_json(r: &StatementResult) -> Value {
    let rows: Vec<Vec<Value>> = r
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .zip(&r.columns)
                .map(|(v, c)| clip_cell(&json_value(v, c)))
                .collect()
        })
        .collect();
    let mut v = json!({
        "sql": r.sql,
        "columns": r.columns.iter().map(|c| &c.name).collect::<Vec<_>>(),
        "duration_ms": (r.duration_ms * 10.0).round() / 10.0,
    });
    if !r.columns.is_empty() {
        v["rows"] = json!(rows);
        v["total_rows"] = json!(r.total_rows);
        if r.truncated {
            v["truncated"] = json!(true);
        }
    } else {
        v["affected_rows"] = json!(r.affected_rows);
        if let Some(id) = r.last_insert_id.filter(|id| *id > 0) {
            v["last_insert_id"] = json!(id);
        }
    }
    if r.warnings > 0 {
        v["warnings"] = json!(r.warnings);
    }
    v
}

fn clip_cell(v: &Value) -> Value {
    match v {
        Value::String(s) if s.chars().count() > MAX_CELL_CHARS => {
            let cut: String = s.chars().take(MAX_CELL_CHARS).collect();
            json!(format!("{cut}…（截斷，共 {} 字）", s.chars().count()))
        }
        other => other.clone(),
    }
}

fn access_name(a: McpAccess) -> &'static str {
    match a {
        McpAccess::Off => "off",
        McpAccess::ReadOnly => "read_only",
        McpAccess::ReadWrite => "read_write",
    }
}

fn str_arg(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn required(args: &Value, key: &str) -> Result<String, ToolError> {
    str_arg(args, key).ok_or_else(|| ToolError(format!("missing argument: {key}")))
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn initialize(params: &Value) -> Value {
    let asked = params.get("protocolVersion").and_then(Value::as_str);
    let version = asked
        .filter(|v| PROTOCOL_VERSIONS.contains(v))
        .unwrap_or(PROTOCOL_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": "mydb-studio", "version": env!("CARGO_PKG_VERSION") },
        "instructions": INSTRUCTIONS,
    })
}

fn tools() -> Value {
    let connection = json!({
        "type": "string",
        "description": "Connection name or id, from list_connections",
    });
    let database = json!({
        "type": "string",
        "description": "Database to use; defaults to the connection's default database",
    });
    let redis_db = json!({
        "type": "integer",
        "minimum": 0,
        "maximum": 15,
        "description": "Redis database number; defaults to the connection's current database",
    });
    let read_only = json!({ "readOnlyHint": true, "openWorldHint": false });
    json!([
        {
            "name": "list_connections",
            "description": "List the MySQL/MariaDB, PostgreSQL and Redis connections saved in MyDB Studio that AI tools may use, with their kind and access level (read_only or read_write).",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": read_only,
        },
        {
            "name": "list_databases",
            "description": "List the databases on a connection, with table counts.",
            "inputSchema": {
                "type": "object",
                "properties": { "connection": connection },
                "required": ["connection"],
            },
            "annotations": read_only,
        },
        {
            "name": "list_tables",
            "description": "List tables and views in a database, with engine, estimated rows, size and comment.",
            "inputSchema": {
                "type": "object",
                "properties": { "connection": connection, "database": database },
                "required": ["connection"],
            },
            "annotations": read_only,
        },
        {
            "name": "describe_table",
            "description": "Get SHOW CREATE TABLE for a table or view: columns, types, indexes and foreign keys.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection": connection,
                    "database": database,
                    "table": { "type": "string" },
                },
                "required": ["connection", "table"],
            },
            "annotations": read_only,
        },
        {
            "name": "run_query",
            "description": "Run SQL (one or more statements separated by ;) and return the results. On read_only connections only SELECT, SHOW, DESCRIBE and EXPLAIN are accepted. Rows per result are capped by max_rows.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection": connection,
                    "sql": { "type": "string" },
                    "database": database,
                    "max_rows": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_ROWS,
                        "description": "Rows to return per result (default 100)",
                    },
                },
                "required": ["connection", "sql"],
            },
            "annotations": { "destructiveHint": true, "openWorldHint": false },
        },
        {
            "name": "explain_query",
            "description": "Show the execution plan of one statement (EXPLAIN, without running it) plus MyDB Studio's checks for full scans and risky statements. On read-only connections only reads can be explained.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection": connection,
                    "sql": { "type": "string" },
                    "database": database,
                },
                "required": ["connection", "sql"],
            },
            "annotations": read_only,
        },
        {
            "name": "redis_list_databases",
            "description": "Redis: list the databases (db0 to db15) with their key counts and keys with an expiry.",
            "inputSchema": {
                "type": "object",
                "properties": { "connection": connection },
                "required": ["connection"],
            },
            "annotations": read_only,
        },
        {
            "name": "redis_scan_keys",
            "description": "Redis: find keys with SCAN (never KEYS), about 500 per call, with each key's type and TTL in seconds (-1 = no expiry). Pass the returned cursor to continue; done is true when the scan is complete.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection": connection,
                    "db": redis_db,
                    "pattern": { "type": "string", "description": "Glob pattern such as user:*; all keys when empty" },
                    "cursor": { "type": "string", "description": "Cursor from the previous call; \"0\" to start" },
                },
                "required": ["connection"],
            },
            "annotations": read_only,
        },
        {
            "name": "redis_get_key",
            "description": "Redis: a key's type, TTL, encoding, memory and length, plus its value: the string, or a page of up to 200 hash fields, list items, set or sorted-set members, or stream entries. Pass the returned next as from for the following page.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection": connection,
                    "db": redis_db,
                    "key": { "type": "string" },
                    "binary": { "type": "boolean", "description": "true when key is hex, as redis_scan_keys returns non-UTF-8 keys" },
                    "from": { "type": "string", "description": "next from the previous page" },
                },
                "required": ["connection", "key"],
            },
            "annotations": read_only,
        },
        {
            "name": "redis_command",
            "description": "Redis: run commands, one per line, written as in redis-cli (quote arguments with spaces). On read_only connections only read commands are accepted. On every connection FLUSHALL, FLUSHDB, KEYS, scripts, CONFIG SET, SHUTDOWN and other commands MyDB Studio asks the user to confirm are refused, and commands are stopped after 30 seconds without a reply.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection": connection,
                    "command": { "type": "string" },
                    "db": redis_db,
                },
                "required": ["connection", "command"],
            },
            "annotations": { "destructiveHint": true, "openWorldHint": false },
        },
    ])
}

/// Serves MCP on stdin/stdout until stdin closes.
pub async fn serve_stdio(store: Store, lock_dir: Option<PathBuf>) -> std::io::Result<()> {
    let mut server = Server::new(store);
    if let Some(dir) = lock_dir {
        server = server.with_lock_dir(dir);
    }
    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    server.serve(stdin, tokio::io::stdout()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> Server {
        let store = Store::open_in_memory().unwrap();
        let mut off = ConnectionProfile::new("hidden", "db.example", "u");
        off.mcp = McpAccess::Off;
        store.save_connection(&off).unwrap();
        store
            .save_connection(&ConnectionProfile::new("Shop", "127.0.0.1", "reader"))
            .unwrap();
        let mut cache = ConnectionProfile::new_redis("cache", "127.0.0.1");
        cache.mcp = McpAccess::ReadWrite;
        store.save_connection(&cache).unwrap();
        Server::new(store)
    }

    #[test]
    fn read_only_refuses_bundled_and_hidden_statements() {
        assert!(check_read_only(false, "SELECT 1; SHOW TABLES").is_ok());
        for sql in [
            // DELIMITER makes the whole line one "statement" for the check.
            "DELIMITER $$\nSELECT 1; COMMIT; DROP TABLE t$$",
            "SELECT * /*!50000 INTO OUTFILE '/tmp/x' */ FROM t",
            "SELECT 1 --x\nINTO OUTFILE '/tmp/x'",
        ] {
            assert!(check_read_only(false, sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn postgres_read_only_checks() {
        assert!(check_read_only(true, "SELECT 1; SHOW search_path").is_ok());
        for sql in [
            "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d",
            "SELECT pg_terminate_backend(42)",
            "SELECT 1; SET TRANSACTION READ WRITE",
        ] {
            assert!(check_read_only(true, sql).is_err(), "{sql}");
        }
        assert!(explain_target(true, "(ANALYZE) DELETE FROM t").is_err());
    }

    #[test]
    fn explain_takes_one_plain_statement() {
        assert_eq!(
            explain_target(false, "DELETE FROM t WHERE a = 1").unwrap(),
            "DELETE FROM t WHERE a = 1"
        );
        for sql in [
            "SELECT 1; DELETE FROM t",
            "DELIMITER $$\nSELECT 1; DELETE FROM t$$",
            "ANALYZE SELECT 1",
            "SELECT /*! 1; DELETE FROM t */",
            "",
        ] {
            assert!(explain_target(false, sql).is_err(), "{sql}");
        }
    }

    async fn ask(s: &Server, msg: Value) -> Value {
        s.handle_line(&msg.to_string()).await.unwrap()
    }

    #[tokio::test]
    async fn handshake_and_tool_list() {
        let s = server();
        let init = ask(
            &s,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}),
        )
        .await;
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init["result"]["serverInfo"]["name"], "mydb-studio");
        assert!(
            s.handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .await
                .is_none()
        );
        let list = ask(&s, json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"run_query") && names.contains(&"list_connections"));
        let unknown = ask(&s, json!({"jsonrpc":"2.0","id":3,"method":"nope"})).await;
        assert_eq!(unknown["error"]["code"], -32601);
        let bad = s.handle_line("{not json").await.unwrap();
        assert_eq!(bad["error"]["code"], -32700);
    }

    #[tokio::test]
    async fn hidden_connections_stay_hidden() {
        let s = server();
        let out = ask(
            &s,
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_connections","arguments":{}}}),
        )
        .await;
        let conns = &out["result"]["structuredContent"]["connections"];
        assert_eq!(conns.as_array().unwrap().len(), 2);
        let named = |n: &str| {
            conns
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["name"] == n)
                .unwrap()
        };
        assert_eq!(named("Shop")["access"], "read_only");
        assert_eq!(named("Shop")["kind"], "mysql");
        assert_eq!(named("cache")["kind"], "redis");
        assert_eq!(named("cache")["access"], "read_write");
        assert_eq!(named("cache")["default_database"], "db0");
        // No password or other secret is listed.
        assert!(!out.to_string().contains("password"));

        // Hidden, or the wrong kind of connection for the tool.
        for (tool, name) in [
            ("run_query", "hidden"),
            ("run_query", "cache"),
            ("redis_command", "hidden"),
            ("redis_command", "Shop"),
        ] {
            let out = ask(
                &s,
                json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":tool,"arguments":{"connection":name,"sql":"SELECT 1","command":"PING"}}}),
            )
            .await;
            assert_eq!(out["result"]["isError"], true, "{tool} {name}");
        }
    }

    #[test]
    fn redis_command_checks() {
        assert!(check_redis_commands(true, "GET a\n# comment\nHGETALL h").is_ok());
        assert!(check_redis_commands(false, "SET a 1\nEXPIRE a 60").is_ok());
        for text in [
            "SET a 1",
            "GET a\nDEL a",
            "CONFIG GET requirepass",
            "EVAL_RO x 0",
        ] {
            assert!(check_redis_commands(true, text).is_err(), "{text}");
        }
        // Refused on read-write connections too.
        for text in [
            "FLUSHALL",
            "GET a\nFLUSHDB",
            "KEYS *",
            "EVAL \"return 1\" 0",
            "CONFIG SET maxmemory 1",
            "SUBSCRIBE ch",
            "AUTH secret",
            "SET a \"open",
            "",
            "# only a comment",
        ] {
            assert!(check_redis_commands(false, text).is_err(), "{text}");
        }
        // The password doesn't end up in the error.
        let e = check_redis_commands(false, "AUTH user hunter2").unwrap_err();
        assert!(!e.0.contains("hunter2"));
    }

    #[test]
    fn redis_replies_as_json() {
        let r = Reply::Array {
            items: vec![
                Reply::Nil,
                Reply::Integer { value: 3 },
                Reply::Text {
                    value: "x".into(),
                    binary: false,
                },
                Reply::Text {
                    value: "FF".into(),
                    binary: true,
                },
            ],
        };
        assert_eq!(reply_json(&r), json!([null, 3, "x", "0xFF"]));
        let many = Reply::Array {
            items: vec![Reply::Integer { value: 1 }; MAX_ROWS + 5],
        };
        assert_eq!(reply_json(&many).as_array().unwrap().len(), MAX_ROWS + 1);
        assert_eq!(parse_db("db3").unwrap(), 3);
        assert!(parse_db("16").is_err());
    }

    #[test]
    fn read_only_refuses_changes() {
        assert!(check_read_only(false, "SELECT 1; SHOW TABLES").is_ok());
        for sql in [
            "DELETE FROM t",
            "SELECT 1; DROP TABLE t",
            "SELECT * FROM t FOR UPDATE",
            "SET GLOBAL read_only = 0",
            "",
        ] {
            assert!(check_read_only(false, sql).is_err(), "{sql}");
        }
    }

    #[tokio::test]
    async fn follows_the_app_lock_even_after_a_crash() {
        let dir = std::env::temp_dir().join(format!("mydb-mcp-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let s = server().with_lock_dir(dir.clone());
        let list = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_connections","arguments":{}}});
        let refused = |out: &Value| {
            out["result"]["isError"] == true
                && out["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("locked")
        };

        // Lock off: always allowed.
        assert!(!refused(&ask(&s, list.clone()).await));

        let mut settings = s.store.lock().unwrap().get_settings().unwrap();
        settings.lock_mode = "system".into();
        settings.lock_on_start = true;
        s.store.lock().unwrap().save_settings(&settings).unwrap();
        let running = dir.join(mydb_core::RUNNING_FLAG);
        let lock = dir.join(mydb_core::LOCK_FLAG);

        // The app runs (holding the running flag): its lock flag decides.
        let app = mydb_core::running::hold(&running).unwrap();
        std::fs::write(&lock, "").unwrap();
        assert!(refused(&ask(&s, list.clone()).await));
        std::fs::remove_file(&lock).unwrap();
        assert!(!refused(&ask(&s, list.clone()).await));

        // The app crashed while unlocked: no lock flag, and a running flag
        // nobody holds, so lock on start applies.
        drop(app);
        assert!(refused(&ask(&s, list.clone()).await));
        std::fs::remove_file(&running).unwrap();
        assert!(refused(&ask(&s, list.clone()).await));

        settings.lock_on_start = false;
        s.store.lock().unwrap().save_settings(&settings).unwrap();
        assert!(!refused(&ask(&s, list).await));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
