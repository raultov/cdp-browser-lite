mod support;

use std::time::Duration;

use cdp_browser_lite::test_support::mock_devtools::{MockDevTools, MockWsBehavior};
use cdp_lite::browser::BrowserClient;
use futures_util::StreamExt;
use serde_json::{Value, json};

async fn connect_browser(mock: &MockDevTools) -> BrowserClient {
    BrowserClient::connect(
        &format!("127.0.0.1:{}", mock.http_port),
        Duration::from_secs(3),
    )
    .await
    .expect("BrowserClient must connect to the mock")
}

#[tokio::test]
async fn given_mock_when_browser_client_connects_then_succeeds() {
    let mock = MockDevTools::start(MockWsBehavior::StayOpen).await;
    let browser = connect_browser(&mock).await;

    let targets = browser
        .list_targets()
        .await
        .expect("list_targets must reach the mock");
    assert!(!targets.is_empty(), "mock must report seeded targets");
}

#[tokio::test]
async fn given_mock_when_list_targets_then_returns_seeded_targets() {
    let mock = MockDevTools::start(MockWsBehavior::StayOpen).await;
    let browser = connect_browser(&mock).await;

    let targets = browser.list_targets().await.expect("list_targets");
    let ids: Vec<&str> = targets.iter().map(|t| t.target_id.as_str()).collect();

    assert_eq!(
        ids,
        ["T-page-1", "T-devtools", "T-worker"],
        "list_targets must return the seeded targets in order"
    );
}

#[tokio::test]
async fn given_mock_when_list_tabs_then_excludes_devtools_and_workers() {
    let mock = MockDevTools::start(MockWsBehavior::StayOpen).await;
    let browser = connect_browser(&mock).await;

    let tabs = browser.list_tabs().await.expect("list_tabs");
    let ids: Vec<&str> = tabs.iter().map(|t| t.target_id.as_str()).collect();

    assert_eq!(
        ids,
        ["T-page-1"],
        "list_tabs must drop the devtools page and the service worker"
    );
}

#[tokio::test]
async fn given_mock_when_create_target_then_returns_unique_target_id() {
    let mock = MockDevTools::start(MockWsBehavior::StayOpen).await;
    let browser = connect_browser(&mock).await;

    let response = browser
        .client()
        .send_raw_command(
            "Target.createTarget",
            json!({ "url": "https://example.test/" }),
        )
        .await
        .expect("createTarget must succeed");

    let target_id = response
        .result
        .as_ref()
        .and_then(|r| r.get("targetId"))
        .and_then(|v| v.as_str())
        .expect("createTarget response must carry a targetId");

    assert!(
        target_id.starts_with("T-"),
        "mock-generated target id must use the T- prefix, got {target_id}"
    );

    let targets = browser.list_targets().await.expect("list_targets");
    assert!(
        targets.iter().any(|t| t.target_id == target_id),
        "created target {target_id} must appear in list_targets"
    );
}

#[tokio::test]
async fn given_mock_when_attach_to_target_then_returns_unique_session_id() {
    let mock = MockDevTools::start(MockWsBehavior::StayOpen).await;
    let browser = connect_browser(&mock).await;

    let tab = browser
        .attach("T-page-1")
        .await
        .expect("attach must succeed");

    assert!(
        tab.session_id().starts_with("S-"),
        "mock-generated session id must use the S- prefix, got {}",
        tab.session_id()
    );
}

#[tokio::test]
async fn given_mock_when_close_target_then_target_disappears() {
    let mock = MockDevTools::start(MockWsBehavior::StayOpen).await;
    let browser = connect_browser(&mock).await;

    let tab = browser
        .new_tab("https://example.test/")
        .await
        .expect("new_tab must succeed");
    let target_id = tab.target_id().to_string();

    browser
        .close_tab(&target_id)
        .await
        .expect("close_tab must succeed");

    let targets = browser.list_targets().await.expect("list_targets");
    assert!(
        !targets.iter().any(|t| t.target_id == target_id),
        "closed target must disappear from list_targets"
    );
}

#[tokio::test]
async fn given_mock_when_attaching_twice_then_two_distinct_sessions() {
    let mock = MockDevTools::start(MockWsBehavior::StayOpen).await;
    let browser = connect_browser(&mock).await;

    let first = browser.attach("T-page-1").await.expect("first attach");
    let second = browser.attach("T-page-1").await.expect("second attach");

    assert_ne!(
        first.session_id(),
        second.session_id(),
        "two attaches to the same target must yield two distinct sessions"
    );

    for tab in [&first, &second] {
        tab.send_raw_command("Target.activateTarget", json!({}))
            .await
            .expect("each session must be independently usable");
    }
}

/// MCK-01: Commands are recorded in order with method, params and sessionId.
#[tokio::test]
async fn given_commands_sent_when_recorded_then_order_params_and_session_id_are_preserved() {
    // Given
    let mock = MockDevTools::start(MockWsBehavior::StayOpen).await;
    let browser = connect_browser(&mock).await;
    let tab = browser.attach("T-page-1").await.expect("attach");
    let session_id = tab.session_id().to_string();

    // When
    tab.send_raw_command("Page.navigate", json!({ "url": "https://example.test" }))
        .await
        .expect("send Page.navigate");

    // Then
    let cmds = mock.commands();
    assert!(!cmds.is_empty(), "mock must record received commands");

    let nav_cmds = mock.commands_named("Page.navigate");
    assert_eq!(nav_cmds.len(), 1, "expected 1 Page.navigate command");
    let nav = &nav_cmds[0];
    assert_eq!(nav.method, "Page.navigate");
    assert_eq!(
        nav.params,
        json!({ "url": "https://example.test" }),
        "params must be recorded verbatim"
    );
    assert_eq!(
        nav.session_id.as_deref(),
        Some(session_id.as_str()),
        "session_id must match the tab"
    );
    assert!(nav.connection > 0, "connection id must be positive");
}

/// MCK-02: wait_for_command resolves on arrival and returns None on timeout.
#[tokio::test]
async fn given_wait_for_command_when_command_arrives_then_resolves_and_when_timeout_returns_none() {
    // Given
    let mock = MockDevTools::start(MockWsBehavior::StayOpen).await;
    let browser = connect_browser(&mock).await;

    // Timeout case: command never sent
    // When
    let none_res = mock
        .wait_for_command("Page.nonExistentMethod", Duration::from_millis(50))
        .await;
    // Then
    assert!(
        none_res.is_none(),
        "wait_for_command must return None on timeout"
    );

    // Arrival case: command sent concurrently
    // Given
    let tab = browser.attach("T-page-1").await.expect("attach");
    // When
    let send_handle = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        tab.send_raw_command("Page.reload", json!({ "ignoreCache": true }))
            .await
            .expect("reload");
    });

    let arrived = mock
        .wait_for_command("Page.reload", Duration::from_secs(2))
        .await;
    send_handle.await.expect("send task completed");

    // Then
    assert!(
        arrived.is_some(),
        "wait_for_command must resolve on arrival"
    );
    let cmd = arrived.unwrap();
    assert_eq!(cmd.method, "Page.reload");
    assert_eq!(cmd.params, json!({ "ignoreCache": true }));
}

/// MCK-03: emit reaches a CdpClient::on_domain subscriber; with a sessionId it reaches only the matching Tab's on_domain.
#[tokio::test]
async fn given_emit_when_called_then_reaches_domain_subscribers_filtered_by_session_id() {
    // Given
    let mock = MockDevTools::start(MockWsBehavior::StayOpen).await;
    let browser = connect_browser(&mock).await;

    let tab1 = browser.attach("T-page-1").await.expect("attach tab1");
    let tab2 = browser.new_tab("about:blank").await.expect("new tab2");

    let mut browser_events = browser.client().on_domain("Page");
    let mut tab1_events = tab1.on_domain("Page");
    let mut tab2_events = tab2.on_domain("Page");

    // When 1: emit browser-level event (no sessionId)
    mock.emit("Page.browserEvent", json!({ "scope": "browser" }), None);

    // Then 1: browser_events receives it, tabs do not
    let ev = tokio::time::timeout(Duration::from_secs(1), browser_events.next())
        .await
        .expect("browser_events timeout")
        .expect("stream ended")
        .expect("cdp result");
    assert_eq!(ev.method.as_deref(), Some("Page.browserEvent"));
    assert_eq!(ev.params, Some(json!({ "scope": "browser" })));

    // When 2: emit session-scoped event for tab1
    mock.emit(
        "Page.tab1Event",
        json!({ "scope": "tab1" }),
        Some(tab1.session_id()),
    );

    // Then 2: tab1 receives it, tab2 does not
    let t1_ev = tokio::time::timeout(Duration::from_secs(1), tab1_events.next())
        .await
        .expect("tab1_events timeout")
        .expect("stream ended")
        .expect("cdp result");
    assert_eq!(t1_ev.method.as_deref(), Some("Page.tab1Event"));
    assert_eq!(t1_ev.params, Some(json!({ "scope": "tab1" })));

    // Verify tab2 did NOT receive tab1's event
    let t2_ev = tokio::time::timeout(Duration::from_millis(50), tab2_events.next()).await;
    assert!(
        t2_ev.is_err() || matches!(t2_ev, Ok(None)),
        "tab2 must not receive tab1's session event"
    );
}

/// MCK-04: clear_commands empties the record.
#[tokio::test]
async fn given_recorded_commands_when_clear_commands_then_record_is_empty() {
    // Given
    let mock = MockDevTools::start(MockWsBehavior::StayOpen).await;
    let browser = connect_browser(&mock).await;
    let tab = browser.attach("T-page-1").await.expect("attach");
    tab.send_raw_command("Page.enable", json!({}))
        .await
        .expect("enable");
    assert!(!mock.commands().is_empty(), "commands must be recorded");

    // When
    mock.clear_commands();

    // Then
    assert!(
        mock.commands().is_empty(),
        "commands must be empty after clear_commands"
    );
    assert!(
        mock.commands_named("Page.enable").is_empty(),
        "commands_named must also be empty"
    );
}

/// MCK-05: respond_with overrides one method's reply.
#[tokio::test]
async fn given_respond_with_when_matching_command_sent_then_returns_custom_reply() {
    // Given
    let mock = MockDevTools::start(MockWsBehavior::StayOpen).await;
    let browser = connect_browser(&mock).await;
    let tab = browser.attach("T-page-1").await.expect("attach");

    mock.respond_with("Custom.testMethod", |params| {
        let echo = params.get("echo").and_then(Value::as_str).unwrap_or("");
        json!({
            "echoed": echo,
            "customField": 42
        })
    });

    // When
    let resp = tab
        .send_raw_command("Custom.testMethod", json!({ "echo": "hello world" }))
        .await
        .expect("custom command must succeed");

    // Then
    let res = resp.result.expect("result must be present");
    assert_eq!(res["echoed"], "hello world");
    assert_eq!(res["customField"], 42);

    // Also verify CDP error override:
    mock.respond_with("Custom.failingMethod", |_| {
        json!({
            "error": {
                "code": -32000,
                "message": "simulated failure"
            }
        })
    });

    let err_resp = tab
        .send_raw_command("Custom.failingMethod", json!({}))
        .await;
    assert!(
        err_resp.is_err(),
        "command returning error object must fail in cdp-lite"
    );
}

#[tokio::test]
async fn given_emit_on_when_called_then_reaches_only_targeted_connection() {
    // Given
    let mock = MockDevTools::start(MockWsBehavior::StayOpen).await;
    let browser = connect_browser(&mock).await;
    let mut browser_events = browser.client().on_domain("Custom");

    // Discover the connection id by triggering a command
    browser
        .client()
        .send_raw_command("Custom.ping", json!({}))
        .await
        .expect("ping");
    let cmds = mock.commands_named("Custom.ping");
    assert_eq!(cmds.len(), 1);
    let conn_id = cmds[0].connection;

    // When
    let sent = mock.emit_on(conn_id, "Custom.targetedEvent", json!({ "key": "value" }));
    assert!(sent, "emit_on should report success for active connection");

    // Then
    let ev = tokio::time::timeout(Duration::from_secs(1), browser_events.next())
        .await
        .expect("timeout")
        .expect("stream ended")
        .expect("cdp result");
    assert_eq!(ev.method.as_deref(), Some("Custom.targetedEvent"));
    assert_eq!(ev.params, Some(json!({ "key": "value" })));

    // Emitting on a non-existent connection returns false
    assert!(!mock.emit_on(9999, "Custom.ghost", json!({})));
}
