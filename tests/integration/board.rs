use coordinator_mcp::board::{Board, BoardError, NewTask};

use crate::support::Board as Server;

fn client(server: &Server) -> Board {
    Board::new(&server.url, Some(server.config_home.clone()))
}

fn task<'a>(key: &'a str, text: &'a str, who: &'a str, needs: &'a [String]) -> NewTask<'a> {
    NewTask { idempotency: key, channel: "coord/f1", text, step: "code", assignee: who, needs }
}

#[tokio::test]
async fn board_keeps_the_order_and_who_may_take_what() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let b = client(&server);
    let code = b.create_task(&task("k1", "code", "f1/api", &[])).await.unwrap();
    assert_eq!(b.create_task(&task("k1", "code", "f1/api", &[])).await.unwrap(), code, "a repeat makes nothing new");
    let needs = [code.clone()];
    let review = b.create_task(&task("k2", "review", "f1/api-codex", &needs)).await.unwrap();

    assert!(
        matches!(b.claim(&review, "f1/api-codex").await, Err(BoardError::Refused { .. })),
        "claimed before its need"
    );
    assert!(matches!(b.claim(&code, "f1/api-codex").await, Err(BoardError::Refused { .. })), "taken by another agent");
    let claim = b.claim(&code, "f1/api").await.unwrap();
    b.renew(&code, "f1/api", &claim).await.unwrap();
    b.complete(&code, "f1/api", &claim, "commit abc").await.unwrap();
    b.claim(&review, "f1/api-codex").await.unwrap();
    assert_eq!(b.task_state(&code).await.unwrap(), "completed");
    assert_eq!(b.task_state(&review).await.unwrap(), "claimed");
}

#[tokio::test]
async fn a_task_can_be_held_for_an_answer_and_called_off() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let b = client(&server);
    let id = b.create_task(&task("k1", "code", "f1/api", &[])).await.unwrap();
    let claim = b.claim(&id, "f1/api").await.unwrap();
    b.block(&id, "f1/api", Some(&claim), "Which port?").await.unwrap();
    assert_eq!(b.task_state(&id).await.unwrap(), "blocked");
    b.unblock(&id).await.unwrap();
    assert_eq!(b.task_state(&id).await.unwrap(), "ready");
    b.cancel(&id, "plan cancelled").await.unwrap();
    assert_eq!(b.task_state(&id).await.unwrap(), "canceled");
    let next = b.create_task(&task("k2", "review", "f1/ui", std::slice::from_ref(&id))).await.unwrap();
    assert_eq!(b.task_state(&next).await.unwrap(), "ready", "it can't wait for a task that will never be done");
}

#[tokio::test]
async fn messages_reach_the_agents_they_name() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let b = client(&server);
    let thread = b.start_thread("m0", "coord/f1", "lead", "Feature f1").await.unwrap();
    b.reply("m1", &thread, "f1/api", "joined").await.unwrap();
    b.reply("m2", &thread, "f1/ui", "joined").await.unwrap();
    b.inbox("f1/api").await.unwrap();
    let text = format!("{} what does the API return?", b.mention("f1/api").await.unwrap());
    let id = b.reply("m3", &thread, "f1/ui", &text).await.unwrap();
    assert_eq!(b.reply("m3", &thread, "f1/ui", &text).await.unwrap(), id, "a retry posts once");

    let messages = b.thread(&thread).await.unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!((messages[3].from.as_str(), messages[1].from.as_str()), ("f1/ui", "f1/api"));
    let news = b.inbox("f1/api").await.unwrap();
    assert_eq!(news.len(), 1, "{news:?}");
    assert!(news[0].text.contains("what does the API return?"));
    assert!(b.inbox("f1/api").await.unwrap().is_empty(), "reading it marks it read");
}

#[tokio::test]
async fn a_board_that_is_down_is_a_different_error_from_a_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let b = client(&server);
    assert!(matches!(b.task_state("1").await, Err(BoardError::Refused { .. })));
    drop(server);
    assert!(matches!(b.task_state("1").await, Err(BoardError::Unavailable(_))));
}

#[tokio::test]
async fn a_message_deleted_on_board_hides_no_others() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let b = client(&server);
    let thread = b.start_thread("m0", "coord/f1", "lead", "Feature f1").await.unwrap();
    b.reply("m1", &thread, "f1/api", "joined").await.unwrap();
    b.inbox("f1/api").await.unwrap();
    let to = b.mention("f1/api").await.unwrap();
    let first = b.reply("m2", &thread, "f1/ui", &format!("{to} one")).await.unwrap();
    b.reply("m3", &thread, "f1/ui", &format!("{to} two")).await.unwrap();
    b.reply("m4", &thread, "f1/ui", &format!("{to} three")).await.unwrap();
    let saved = std::fs::read_dir(server.config_home.join("board/local")).unwrap().next().unwrap().unwrap();
    let saved: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(saved.path()).unwrap()).unwrap();
    let delete = reqwest::Client::new()
        .post(format!("{}/messages/{first}/delete", server.url))
        .bearer_auth(saved["token"].as_str().unwrap())
        .header("x-board-profile", "f1/ui")
        .json(&serde_json::json!({}));
    assert!(delete.send().await.unwrap().status().is_success());
    let news = b.inbox("f1/api").await.unwrap();
    assert_eq!(news.len(), 2, "{news:?}");
    assert!(news[0].text.contains("two") && news[1].text.contains("three"));
}
