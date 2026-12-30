//! The XTB connector over HTTP, the sidecar stubbed. The relay of the remote browser's screen is
//! shared code, covered by the AMEX tests. Every value here is synthetic.

use picsou::ledger::sidecar::SidecarBank;
use picsou::testing::{Client, TestApp};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use wiremock::matchers::{body_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::support::{
    admin, answer, app_with_sidecar, check_kept_by_hand, count, d, fail, member, session_of,
    settle, store_session, sync_stored,
};

const URL: &str = "XTB_AUTH_URL";
const BASE: &str = "/api/xtb";
const BANK: SidecarBank = SidecarBank::Xtb;

/// The sidecar spells amounts as strings.
fn account(id: &str, kind: &str, total: &str, cash: &str, positions: Vec<Value>) -> Value {
    json!({
        "externalId": id, "kind": kind, "currency": "EUR", "totalValue": total, "cash": cash,
        "positions": positions, "leveragedPositions": 0, "snapshotComplete": true
    })
}

fn position(symbol: &str, quantity: &str, open: &str, price: &str, value: &str) -> Value {
    json!({
        "symbol": symbol, "name": format!("{symbol} name"), "currency": "EUR",
        "quantity": quantity, "averageOpenPrice": open, "price": price, "marketValue": value
    })
}

fn pea() -> Value {
    account(
        "xtb_2002",
        "PEA",
        "1250.00",
        "250.00",
        vec![position("ABC.FR", "10", "80", "100", "1000.00")],
    )
}

fn empty_trading() -> Value {
    account("xtb_1001", "TRADING", "0", "0", vec![])
}

async fn stub_status(sidecar: &MockServer, process_id: &str, body: Value) {
    Mock::given(method("GET"))
        .and(path(format!("/remote/status/{process_id}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(sidecar)
        .await;
}

async fn start(sidecar: &MockServer, client: &Client, process_id: &str) {
    answer(
        sidecar,
        "/remote/start",
        json!({ "processId": process_id, "status": "WAITING_LOGIN" }),
    )
    .await;
    let started = client
        .post("/api/xtb/webview/start")
        .json(&json!({ "viewport": { "width": 412, "height": 860 } }))
        .send()
        .await;
    assert_eq!(started.status, 200, "{}", started.text());
    assert_eq!(
        started.json(),
        json!({ "processId": process_id, "status": "WAITING_LOGIN", "remoteView": true })
    );
}

async fn poll(client: &Client, process_id: &str) -> Value {
    client
        .get(&format!("/api/xtb/webview/status/{process_id}"))
        .send()
        .await
        .json()
}

async fn accounts(app: &TestApp) -> Vec<(String, String, String, Decimal, Option<Decimal>)> {
    picsou::db::query_as(
        "SELECT external_account_id, name, type::text, current_balance, cash_balance FROM account \
         WHERE deleted_at IS NULL ORDER BY external_account_id",
    )
    .fetch_all(&app.state.db)
    .await
    .expect("accounts")
}

#[tokio::test]
async fn a_sign_in_stores_the_session_encrypted_and_imports_the_pea() {
    let sidecar = MockServer::start().await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (client, member_id) = admin(&app).await;
    let (other, _) = member(&app, "other-xtb").await;
    start(&sidecar, &client, "p-1").await;
    stub_status(
        &sidecar,
        "p-1",
        json!({ "status": "DONE", "sessionState": "plain-ticket" }),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/accounts"))
        .and(body_json(json!({ "sessionState": "plain-ticket" })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([empty_trading(), pea()])))
        .expect(1)
        .mount(&sidecar)
        .await;

    // The attempt belongs to the member who started it.
    assert_eq!(poll(&other, "p-1").await["code"], "AUTH_ATTEMPT_EXPIRED");
    assert_eq!(
        other
            .post("/api/xtb/webview/cancel/p-1")
            .send()
            .await
            .json(),
        json!({ "cancelled": false })
    );

    let done = poll(&client, "p-1").await;
    settle(&app).await;

    assert_eq!(done["status"], "SYNCING", "{done}");
    assert!(done.get("sessionState").is_none());
    let row = session_of(&app, BANK, member_id).await.expect("session");
    assert_eq!(
        app.state.crypto.decrypt(&row.session_state).unwrap(),
        "plain-ticket"
    );
    // The trading account XTB opens with a PEA never held anything: it is not imported.
    assert_eq!(
        accounts(&app).await,
        vec![(
            "xtb_2002".to_owned(),
            "PEA XTB".to_owned(),
            "PEA".to_owned(),
            d("1250"),
            Some(d("250"))
        )]
    );
    let holding: (
        String,
        Decimal,
        Option<Decimal>,
        Option<Decimal>,
        Option<Decimal>,
    ) = picsou::db::query_as(
        "SELECT ticker, quantity, average_buy_in, provider_value_eur, provider_pnl_eur \
             FROM account_holding",
    )
    .fetch_one(&app.state.db)
    .await
    .expect("holding");
    assert_eq!(
        holding,
        (
            "ABC.PA".to_owned(),
            d("10"),
            Some(d("80")),
            Some(d("1000")),
            Some(d("200"))
        )
    );
}

#[tokio::test]
async fn a_trading_account_is_imported_once_used_and_followed_down_to_zero() {
    let sidecar = MockServer::start().await;
    answer(
        &sidecar,
        "/accounts",
        json!([account("xtb_1001", "TRADING", "500", "500", vec![])]),
    )
    .await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (client, member_id) = admin(&app).await;
    let status = sync_stored(&app, &client, BANK, member_id, BASE).await;
    assert_eq!(status["syncStatus"], "SUCCESS", "{status}");
    let stored = accounts(&app).await;
    assert_eq!(
        (stored[0].1.as_str(), stored[0].2.as_str(), stored[0].3),
        ("XTB", "COMPTE_TITRES", d("500"))
    );

    sidecar.reset().await;
    answer(&sidecar, "/accounts", json!([empty_trading()])).await;
    client.post("/api/xtb/sync").send().await;
    settle(&app).await;

    assert_eq!(accounts(&app).await[0].3, Decimal::ZERO);
}

#[tokio::test]
async fn a_partial_or_unreadable_answer_writes_nothing() {
    let mut partial = pea();
    partial["snapshotComplete"] = json!(false);
    let mut no_cash = pea();
    no_cash.as_object_mut().unwrap().remove("cash");
    let mut no_rate = pea();
    no_rate["currency"] = json!("ZZZ");
    for (body, code) in [
        (json!([partial]), "PORTFOLIO_INCOMPLETE"),
        (json!([]), "PORTFOLIO_INCOMPLETE"),
        (json!([pea(), pea()]), "INVALID_DATA"),
        (json!([no_rate]), "UPSTREAM_UNAVAILABLE"),
        (json!([no_cash]), "UPSTREAM_UNAVAILABLE"),
    ] {
        let sidecar = MockServer::start().await;
        answer(&sidecar, "/accounts", body.clone()).await;
        let app = app_with_sidecar(URL, &sidecar).await;
        let (client, member_id) = admin(&app).await;

        let status = sync_stored(&app, &client, BANK, member_id, BASE).await;

        assert_eq!(status["syncStatus"], "FAILED", "{body}");
        assert_eq!(status["lastSyncError"], code, "{body}");
        assert!(accounts(&app).await.is_empty(), "{body}");
    }
}

#[tokio::test]
async fn an_expired_session_waits_for_the_member() {
    let sidecar = MockServer::start().await;
    fail(
        &sidecar,
        "/accounts",
        401,
        json!({ "detail": "SESSION_EXPIRED" }),
    )
    .await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (client, member_id) = admin(&app).await;

    let status = sync_stored(&app, &client, BANK, member_id, BASE).await;

    assert_eq!(status["isActive"], false);
    assert_eq!(status["lastSyncError"], "SESSION_EXPIRED");
}

#[tokio::test]
async fn a_failed_sign_in_says_why_and_stores_nothing() {
    let sidecar = MockServer::start().await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (client, member_id) = admin(&app).await;
    start(&sidecar, &client, "p-2").await;
    stub_status(
        &sidecar,
        "p-2",
        json!({ "status": "FAILED", "errorCode": "AUTH_ATTEMPT_EXPIRED" }),
    )
    .await;

    assert_eq!(
        poll(&client, "p-2").await,
        json!({ "status": "FAILED", "errorCode": "AUTH_ATTEMPT_EXPIRED" })
    );
    assert!(session_of(&app, BANK, member_id).await.is_none());
}

#[tokio::test]
async fn disconnecting_voids_the_sign_in_and_deletes_the_firefox_profile() {
    let sidecar = MockServer::start().await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (client, member_id) = admin(&app).await;
    store_session(&app, BANK, member_id, "plain-state").await;
    start(&sidecar, &client, "p-3").await;
    Mock::given(method("POST"))
        .and(path("/remote/cancel/p-3"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "cancelled": true })))
        .expect(1)
        .mount(&sidecar)
        .await;
    Mock::given(method("POST"))
        .and(path("/remote/forget"))
        .and(body_json(
            json!({ "profileKey": format!("member-{member_id}") }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "forgotten": true })))
        .expect(1)
        .mount(&sidecar)
        .await;

    assert_eq!(client.delete("/api/xtb/session").send().await.status, 204);

    assert!(session_of(&app, BANK, member_id).await.is_none());
    assert_eq!(poll(&client, "p-3").await["code"], "AUTH_ATTEMPT_EXPIRED");
    sidecar.verify().await;
}

#[tokio::test]
async fn deleting_the_last_account_removes_the_connection() {
    let sidecar = MockServer::start().await;
    answer(&sidecar, "/accounts", json!([pea()])).await;
    answer(&sidecar, "/remote/forget", json!({ "forgotten": true })).await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (client, member_id) = admin(&app).await;
    sync_stored(&app, &client, BANK, member_id, BASE).await;
    let id = count(&app, "SELECT id FROM account").await;

    let deleted = client
        .delete(&format!("/api/accounts/{id}?removeConnection=true"))
        .send()
        .await;

    assert!(deleted.status.as_u16() < 300, "{}", deleted.text());
    assert!(session_of(&app, BANK, member_id).await.is_none());
}

#[tokio::test]
async fn reconcile_keeps_the_profiles_of_connected_members_only() {
    let sidecar = MockServer::start().await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (_, member_id) = admin(&app).await;
    store_session(&app, BANK, member_id, "plain-state").await;
    Mock::given(method("POST"))
        .and(path("/remote/reconcile"))
        .and(body_json(
            json!({ "keep": [format!("member-{member_id}")] }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "deleted": 2 })))
        .mount(&sidecar)
        .await;

    assert_eq!(
        picsou::connectors::xtb::reconcile_remote_profiles(&app.state).await,
        Some(2)
    );
}

#[tokio::test]
async fn an_account_kept_by_hand_is_left_alone() {
    let sidecar = MockServer::start().await;
    answer(&sidecar, "/accounts", json!([pea()])).await;
    check_kept_by_hand(BANK, URL, BASE, &sidecar, "xtb_2002").await;
}

#[tokio::test]
async fn the_desktop_app_offers_no_xtb_sign_in() {
    let sidecar = MockServer::start().await;
    let app = TestApp::builder()
        .with_admin()
        .env(URL, sidecar.uri())
        .env("PICSOU_DESKTOP", "true")
        .spawn()
        .await;
    let (client, _) = admin(&app).await;

    let started = client.post("/api/xtb/webview/start").send().await;

    assert_eq!(started.status, 404, "{}", started.text());
    assert!(sidecar.received_requests().await.unwrap().is_empty());
}
