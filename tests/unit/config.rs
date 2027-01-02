use coordinator_mcp::config::{Config, Isolation, command};

#[test]
fn defaults_are_local_and_strict() {
    let c = Config::parse("").unwrap();
    assert_eq!(c.listen, "127.0.0.1:4110");
    assert_eq!(c.board.url, "http://127.0.0.1:4100/api/board");
    assert_eq!(c.reviewer_isolation, Isolation::Required);
    assert!(!c.ask_before_start && !c.auto_merge, "a merge is what the person is asked about");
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

#[test]
fn the_person_chooses_who_reviews() {
    use coordinator_mcp::model::Provider::{Antigravity, Claude, Codex};
    assert_eq!(Config::parse("").unwrap().reviewers, [Claude, Codex, Antigravity]);
    assert_eq!(Config::parse("reviewers = [\"claude\", \"codex\"]").unwrap().reviewers, [Claude, Codex]);
    for bad in ["[]", "[\"claude\", \"claude\"]", "[\"gemini\"]"] {
        assert!(Config::parse(&format!("reviewers = {bad}")).is_err(), "{bad}");
    }
}

#[test]
fn a_command_for_the_person_names_an_unusual_data_folder() {
    let usual = std::env::home_dir().unwrap().join(".coord");
    assert_eq!(command(&usual, "approve 3"), "coord approve 3");
    assert_eq!(
        command("/Users/u/.coord-panel".as_ref(), "approve 3"),
        "COORD_HOME='/Users/u/.coord-panel' coord approve 3"
    );
    assert_eq!(command("/Users/u/it's".as_ref(), "serve"), r"COORD_HOME='/Users/u/it'\''s' coord serve");
}

#[test]
fn only_available_agents_is_the_persons_choice() {
    assert!(!Config::parse("").unwrap().only_available_agents, "a review that is left out unasked is no review");
    assert!(Config::parse("only_available_agents = true").unwrap().only_available_agents);
}
