//! `store-serve` passes the storage conformance checks that every storage
//! service must.

use ubs_server::Store;

const TOKEN: &str = "conformance-token-conformance-token";

#[tokio::test(flavor = "multi_thread")]
async fn store_serve_conforms() {
    let dir =
        std::env::temp_dir().join(format!("ubs-conformance-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = Store::connect(dir.join("ubs.db"), 4).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = ubs_server::store_serve::store_app(store, TOKEN);
    tokio::spawn(async move { axum::serve(listener, app).await });

    let checks = ubs_store_conformance::run(&url, TOKEN).await;
    let _ = std::fs::remove_dir_all(&dir);
    let failed: Vec<_> = checks
        .iter()
        .filter_map(|c| {
            c.outcome
                .as_ref()
                .err()
                .map(|why| format!("{}: {why}", c.name))
        })
        .collect();
    assert!(failed.is_empty(), "failed checks:\n{}", failed.join("\n"));
    assert!(checks.len() >= 12);
}
