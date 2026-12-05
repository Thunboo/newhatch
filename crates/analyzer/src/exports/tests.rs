use std::io::Read;

use serde_json::Value;

use super::*;
use crate::{
    domain::{CompletedSession, SessionProtocol, SourceInput},
    storage::start_writer,
};

#[test]
fn snapshot_includes_whole_sessions_in_end_time_order_and_survives_retention() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = Catalog::open(dir.path().join("index.sqlite")).unwrap();
    let store = ExportStore::start(dir.path(), catalog.clone()).unwrap();
    let source = |name: &str, port| {
        catalog
            .create_source(&SourceInput {
                collector_id: None,
                name: name.into(),
                port,
                enabled: true,
            })
            .unwrap()
            .id
    };
    let web = source("web", 80);
    let other = source("other", 81);
    let writer = start_writer(
        catalog.clone(),
        dir.path().to_owned(),
        Duration::from_secs(60),
        3,
        32,
    )
    .unwrap();
    let insert = |source_id, end, protocol, collector: &str| {
        assert!(writer.try_store(CompletedSession {
            connection_id: "conn".into(),
            collector_id: collector.into(),
            first_payload_c2s_at: None,
            first_payload_s2c_at: None,
            source_id,
            started_at: 1,
            ended_at: end,
            client_ip: "127.0.0.2".parse().unwrap(),
            client_port: 9000,
            server_ip: "127.0.0.1".parse().unwrap(),
            server_port: 80,
            protocol,
            c2s: "тест\r\nCookie: demo=abc\r\nAuthorization: test\r\n"
                .as_bytes()
                .to_vec(),
            s2c: vec![0, 255, 1],
            flag_direction: FlagDirection::C2s,
            flag_count: 1,
            incomplete: false,
            http: HttpMetadata::default(),
        }));
    };
    let wait_for = |id| {
        let start = Instant::now();
        while catalog.get_session(id).unwrap().is_none() {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    insert(web, 30, SessionProtocol::Http, "b");
    insert(web, 10, SessionProtocol::RawTcp, "a");
    insert(web, 20, SessionProtocol::WebSocket, "a");
    insert(other, 25, SessionProtocol::RawTcp, "a");
    wait_for(4);

    // Drive the worker after creating both snapshots to exercise the exact race.
    let job = store.files.snapshot(web, Some(20), 30).unwrap();
    let all = store.files.snapshot(web, None, 100).unwrap();
    assert_eq!(job.total, 2);
    assert_eq!(
        (all.total, all.period_start, all.period_end),
        (3, Some(10), 30)
    );
    assert!(store.download(job.id).is_err());
    assert!(store.delete(job.id).is_err());
    insert(web, 25, SessionProtocol::Http, "late");
    wait_for(5);
    assert!(store.files.run_next().unwrap());
    assert!(store.files.run_next().unwrap());
    let mut content = String::new();
    store
        .download(job.id)
        .unwrap()
        .read_to_string(&mut content)
        .unwrap();
    let rows: Vec<Value> = content
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["protocol"], "websocket");
    assert_eq!(rows[0]["collector_id"], "a");
    assert_eq!(rows[1]["collector_id"], "b");
    assert_eq!(rows[1]["id"], 1);
    assert_eq!(rows[1]["flag_direction"], "c2s");
    assert_eq!(rows[1]["started_at"], 1);
    assert_eq!(rows[1]["c2s"]["encoding"], "utf-8");
    assert_eq!(
        rows[1]["c2s"]["data"],
        "тест\r\nCookie: demo=abc\r\nAuthorization: test\r\n"
    );
    assert_eq!(rows[1]["s2c"]["encoding"], "base64");
    assert_eq!(rows[1]["s2c"]["data"], "AP8B");
    let ready = store.list(None).unwrap().pop().unwrap();
    assert_eq!((ready.completed, ready.bytes), (2, content.len() as u64));

    let fails = store.files.snapshot(web, None, 100).unwrap();
    catalog
        .connection()
        .unwrap()
        .execute("DELETE FROM sessions WHERE id=3", [])
        .unwrap();
    store.files.run_next().unwrap();
    let failed = store.list(None).unwrap().remove(0);
    assert_eq!(failed.id, fails.id);
    assert_eq!(failed.status, "failed");
    assert_eq!((failed.completed, failed.total), (1, 4));
    assert!(failed.error.unwrap().contains("session 3"));
    assert!(store.download(fails.id).is_err());
    assert!(!store.files.path(fails.id).exists());

    drop(store);
    let reopened = ExportStore::start(dir.path(), catalog.clone()).unwrap();
    let mut copy = String::new();
    reopened
        .download(job.id)
        .unwrap()
        .read_to_string(&mut copy)
        .unwrap();
    assert_eq!(copy, content);
    reopened.delete(job.id).unwrap();
    assert!(reopened.download(job.id).is_err());
    assert!(reopened.download(all.id).is_ok());
    assert!(catalog.get_session(1).unwrap().is_some());
}
