//! Guards `Include`-directive enumeration.
//!
//! ssh2-config issue #30 historically dropped hosts defined in `Include`'d
//! files from `get_hosts()` enumeration. This test builds a realistic split
//! config (main file + `Include <dir>/conf.d/*`) and asserts that hosts from
//! the included file are enumerated alongside the main file's hosts. If a
//! future ssh2-config regresses here, this fails and the documented fallback
//! (hand-rolled Host/HostName/User/Port + Include enumerator in ssh.rs) must
//! be activated.

use std::collections::BTreeSet;

use palette_core::{Prefix, Provider, QueryContext};
use palette_providers::ssh::SshProvider;
use tokio_util::sync::CancellationToken;

fn ctx(term: &str) -> QueryContext {
    QueryContext {
        query_id: 1,
        raw: format!("ssh {term}"),
        term: term.to_string(),
        prefix: Some(Prefix::Ssh),
        max_results: 32,
    }
}

#[tokio::test]
async fn include_directive_hosts_are_enumerated() {
    let dir = tempfile::tempdir().unwrap();
    let conf_d = dir.path().join("conf.d");
    std::fs::create_dir(&conf_d).unwrap();
    std::fs::write(
        conf_d.join("extra.conf"),
        "Host included-host\n    HostName 10.0.0.9\n",
    )
    .unwrap();

    // Two concrete hosts, one wildcard block, one Include with a glob.
    // The Include path is absolute (tempdir-based); relative Include paths
    // resolve against ~/.ssh/, which a test must not depend on.
    let config = format!(
        "Include {tempdir}/conf.d/*\n\
         \n\
         Host alpha\n\
         \tHostName alpha.example.com\n\
         \tUser alice\n\
         \tPort 2222\n\
         \n\
         Host beta\n\
         \tHostName beta.example.com\n\
         \n\
         Host *\n\
         \tUser fallback\n",
        tempdir = dir.path().display()
    );
    let config_path = dir.path().join("config");
    std::fs::write(&config_path, config).unwrap();

    let provider = SshProvider::with_path(config_path);
    let items = provider
        .query(&ctx(""), CancellationToken::new())
        .await
        .unwrap();

    // All three concrete hosts are enumerated — crucially including the one
    // that only exists in the Include'd file (the issue #30 regression).
    let titles: BTreeSet<&str> = items.iter().map(|item| item.title.as_str()).collect();
    assert_eq!(
        titles,
        BTreeSet::from(["alpha", "beta", "included-host"]),
        "expected exactly the three concrete hosts; got {titles:?}"
    );

    // The wildcard `Host *` block must not be listed as a connectable host.
    assert!(!titles.contains("*"), "wildcard block leaked into results");

    let subtitle = |title: &str| {
        items
            .iter()
            .find(|item| item.title == title)
            .unwrap()
            .subtitle
            .clone()
            .unwrap()
    };

    // Explicit params win over the wildcard block.
    assert_eq!(subtitle("alpha"), "alice@alpha.example.com:2222");

    // Documented actual ssh2-config behavior: `query()` merges every
    // matching pattern first-match-wins per option (like OpenSSH), so the
    // `Host *` block's `User fallback` fills the gap for hosts that set no
    // User of their own — including hosts that came in via Include.
    assert_eq!(subtitle("beta"), "fallback@beta.example.com");
    assert_eq!(subtitle("included-host"), "fallback@10.0.0.9");
}
