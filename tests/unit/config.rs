use coordinator_mcp::config::{Config, Isolation};

#[test]
fn defaults_are_local_and_strict() {
    let c = Config::parse("").unwrap();
    assert_eq!(c.listen, "127.0.0.1:4110");
    assert_eq!(c.board.url, "http://127.0.0.1:4100/api/board");
    assert_eq!(c.reviewer_isolation, Isolation::Required);
}

#[test]
fn only_loopback_addresses_are_accepted() {
    assert!(Config::parse("listen = \"0.0.0.0:4110\"").is_err());
    assert!(Config::parse("listen = \"192.168.1.4:4110\"").is_err());
    assert!(Config::parse("[board]\nurl = \"http://example.com/api/board\"").is_err());
    assert!(Config::parse("listen = \"[::1]:4110\"").is_ok());
    // Board listens on this one, and names its token file after it.
    assert!(Config::parse("[board]\nurl = \"http://localhost:4100/api/board\"").is_err());
}

#[test]
fn a_mistyped_key_is_an_error() {
    assert!(Config::parse("reviewer_isolaton = \"best-effort\"").is_err());
}
