use crate::{
    auth::Auth,
    catalog::{Catalog, StoredNode},
    discovery::sanitize,
    storage::Paths,
};
use aimili_model::{CANDIDATE, Node, RESPONSIVE, Settings};
use std::{collections::HashSet, sync::Arc};

fn row(id: &str, code: &str) -> StoredNode {
    StoredNode {
        view: Node {
            id: id.into(),
            code: code.into(),
            protocol: "tcp".into(),
            classification: CANDIDATE.into(),
            ..Node::default()
        },
        config: Arc::from("fixture"),
    }
}

#[test]
fn archive_merge_retains_existing_nodes_and_newer_checks() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths(dir.path().to_owned());
    paths.prepare().unwrap();
    paths
        .write_json(
            "data/nodes-cache.json",
            &vec![row("a", "JP"), row("b", "US")],
        )
        .unwrap();
    let mut catalog = Catalog::restore(&paths, &HashSet::from(["b".to_string()])).unwrap();
    let old_revision = catalog.revision;
    catalog.check("a", RESPONSIVE, 100);
    catalog.put(row("a", "JP"));
    assert_eq!(catalog.entries.len(), 2);
    assert_eq!(catalog.reachable, 1);
    let updates = catalog.updates(Some(old_revision));
    assert!(updates.partial);
    assert_eq!(updates.nodes.len(), 1);
    assert_eq!(updates.nodes[0].latency, 100);
    assert!(
        catalog
            .updates(Some(u64::MAX))
            .nodes
            .iter()
            .any(|n| n.id == "b" && n.favorite)
    );
    let settings = Settings {
        routing_mode: "fixed_region".into(),
        force_country: "JP".into(),
        ..Settings::default()
    };
    assert_eq!(catalog.pool(&settings, "").len(), 1);
    assert_eq!(catalog.pool(&settings, "b")[0].view.id, "b");
}

#[test]
fn remembered_login_survives_reload_and_logout_revokes_it() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths(dir.path().to_owned());
    paths.prepare().unwrap();
    paths
        .write(
            "config/Login.txt",
            b"Username: tester\nPassword: local-test-pass\n",
        )
        .unwrap();
    let origin = "http://127.0.0.1:8686/";
    let auth = Auth::load(&paths, origin).unwrap();
    assert!(
        auth.login("tester", "wrong-password", Some(true))
            .unwrap()
            .is_none()
    );
    let permanent = auth
        .login("tester", "local-test-pass", Some(true))
        .unwrap()
        .unwrap();
    let temporary = auth
        .login("tester", "local-test-pass", Some(false))
        .unwrap()
        .unwrap();
    assert!(auth.authorized(&permanent) && auth.authorized(&temporary));
    let saved = std::fs::read_to_string(paths.at("data/browser-sessions.json")).unwrap();
    assert!(!saved.contains(&permanent));
    let next = Auth::load(&paths, origin).unwrap();
    assert!(next.authorized(&permanent) && !next.authorized(&temporary));
    next.logout(&permanent).unwrap();
    assert!(!Auth::load(&paths, origin).unwrap().authorized(&permanent));
}

#[test]
fn imported_nodes_cannot_replace_local_transport_or_routes() {
    let (_, _, proto, clean) = sanitize("client\nremote 203.0.113.10 1194\nproto tcp-client\nhttp-proxy 127.0.0.1 8888\nredirect-gateway\n<ca>\ncertificate\n</ca>\n").unwrap();
    assert_eq!(proto, "tcp");
    assert!(clean.contains("remote 203.0.113.10 1194"));
    assert!(!clean.contains("http-proxy") && !clean.contains("redirect-gateway"));
    assert!(sanitize("remote 127.0.0.1 1194\n<ca>\n</ca>\n").is_err());
}
