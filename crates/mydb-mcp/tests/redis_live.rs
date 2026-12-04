//! The Redis tools against a real server. Skipped unless `MYDB_TEST_REDIS`
//! is set to `host:port` (e.g. `127.0.0.1:6379`), with
//! `MYDB_TEST_REDIS_PASSWORD` when the server wants one. Uses db 14.

use mydb_core::{ConnectionProfile, McpAccess, RecordFilter, Store};
use mydb_mcp::{RECORD_NOTE, Server};
use serde_json::{Value, json};

fn db_path() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("mydb-mcp-redis-live-{}.db", std::process::id()))
}

fn server() -> Option<Server> {
    let Ok(addr) = std::env::var("MYDB_TEST_REDIS") else {
        eprintln!("MYDB_TEST_REDIS not set, skipping");
        return None;
    };
    let (host, port) = addr.rsplit_once(':').unwrap();
    let store = Store::open(db_path()).unwrap();
    for (name, access) in [("ro", McpAccess::ReadOnly), ("rw", McpAccess::ReadWrite)] {
        let mut p = ConnectionProfile::new_redis(name, host);
        p.port = port.parse().unwrap();
        p.password = std::env::var("MYDB_TEST_REDIS_PASSWORD").ok();
        p.redis_db = 14;
        p.mcp = access;
        store.save_connection(&p).unwrap();
    }
    Some(Server::new(store))
}

async fn call(s: &Server, tool: &str, args: Value) -> Value {
    let msg = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":tool,"arguments":args}});
    s.handle_line(&msg.to_string()).await.unwrap()["result"].clone()
}

fn ok(out: &Value) -> &Value {
    assert_ne!(out["isError"], true, "{out}");
    &out["structuredContent"]
}

#[tokio::test]
async fn redis_tools() {
    let Some(s) = server() else { return };
    let prefix = format!("mydb-mcp-test:{}", std::process::id());
    let cmd = format!(
        "SET {prefix}:s hello\nHSET {prefix}:h a 1 b 2\nRPUSH {prefix}:l x y z\nEXPIRE {prefix}:s 600"
    );
    let out = call(
        &s,
        "redis_command",
        json!({"connection":"rw","command":cmd}),
    )
    .await;
    let out = ok(&out);
    assert!(out.get("error").is_none(), "{out}");
    assert_eq!(out["results"][1]["reply"], 2);
    assert_eq!(out["db"], "db14");

    // Read-only: reads pass, writes are refused before they reach the server.
    let out = call(
        &s,
        "redis_command",
        json!({"connection":"ro","command":format!("GET {prefix}:s\nLRANGE {prefix}:l 0 -1")}),
    )
    .await;
    let out = ok(&out);
    assert_eq!(out["results"][0]["reply"], "hello");
    assert_eq!(out["results"][1]["reply"], json!(["x", "y", "z"]));
    let out = call(
        &s,
        "redis_command",
        json!({"connection":"ro","command":format!("DEL {prefix}:s")}),
    )
    .await;
    assert_eq!(out["isError"], true);
    let out = call(
        &s,
        "redis_command",
        json!({"connection":"rw","command":"FLUSHDB"}),
    )
    .await;
    assert_eq!(out["isError"], true);

    let out = call(
        &s,
        "redis_scan_keys",
        json!({"connection":"ro","pattern":format!("{prefix}:*")}),
    )
    .await;
    let mut keys: Vec<String> = ok(&out)["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k["key"].as_str().unwrap().to_string())
        .collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            format!("{prefix}:h"),
            format!("{prefix}:l"),
            format!("{prefix}:s")
        ]
    );

    let out = call(
        &s,
        "redis_get_key",
        json!({"connection":"ro","key":format!("{prefix}:h")}),
    )
    .await;
    let out = ok(&out);
    assert_eq!(out["info"]["kind"], "hash");
    assert_eq!(out["value"]["rows"].as_array().unwrap().len(), 2);
    let out = call(
        &s,
        "redis_get_key",
        json!({"connection":"ro","key":format!("{prefix}:s"),"db":14}),
    )
    .await;
    assert_eq!(ok(&out)["value"]["text"], "hello");
    let out = call(
        &s,
        "redis_get_key",
        json!({"connection":"ro","key":"nope","db":14}),
    )
    .await;
    assert_eq!(out["isError"], true);

    let out = call(&s, "redis_list_databases", json!({"connection":"ro"})).await;
    assert!(ok(&out)["databases"].as_array().unwrap().len() >= 16);

    // A blocking command with its own short timeout just returns nil.
    let out = call(
        &s,
        "redis_command",
        json!({"connection":"rw","command":format!("BLPOP {prefix}:none 1")}),
    )
    .await;
    assert_eq!(ok(&out)["results"][0]["reply"], Value::Null);

    // Every run is recorded, with the AI note.
    let out = call(
        &s,
        "redis_command",
        json!({"connection":"rw","command":format!("DEL {prefix}:s {prefix}:h {prefix}:l")}),
    )
    .await;
    assert_eq!(ok(&out)["results"][0]["reply"], 3);
    let records = Store::open(db_path())
        .unwrap()
        .list_records(&RecordFilter::default())
        .unwrap();
    assert!(records.len() >= 4, "{}", records.len());
    assert!(records.iter().all(|r| r.note == RECORD_NOTE));
    assert!(records.iter().any(|r| r.sql.starts_with("DEL ")));
    drop(s);
    let _ = std::fs::remove_file(db_path());
}
