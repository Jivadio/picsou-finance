//! The XTB sidecar calls, the validation of a portfolio (all or nothing) and its write over the
//! member's accounts. The sign-in follows the AMEX one (`connectors::amex`), without its stored
//! credentials and without the Desktop WebView.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::AppState;
use crate::connectors::sidecar::portfolio::{self, PortfolioAccount};
use crate::connectors::sidecar::remote_view::{self, Viewport};
use crate::connectors::sidecar::template::error;
use crate::connectors::sidecar::{
    CallError, JobResult, SessionStatusResponse, SidecarClient, SidecarHttp, SidecarSession,
    SyncError, SyncJob, SyncStrategy, SyncTemplate,
};
use crate::db::{AsDbHandle, DbHandle};
use crate::error::{AppError, AppResult};
use crate::ledger::accounts;
use crate::ledger::model::{AccountType, HoldingDraft};
use crate::ledger::prices::prefetch_rates;
use crate::ledger::providers::XTB as PROVIDER;
use crate::ledger::sidecar::{SidecarBank, SidecarErrorCode, SourceSyncResult};
use crate::ledger::sync_values::{clean, limit, sum_complete};
use crate::native_sidecars::is_native_url;

const BANK: SidecarBank = SidecarBank::Xtb;
const ACCOUNTS_TIMEOUT: Duration = Duration::from_secs(90);
const WEBVIEW_TIMEOUT: Duration = Duration::from_secs(30);
/// The sidecar keeps a remote-browser attempt 10 minutes.
const ATTEMPT_SECONDS: i64 = 660;

/// The sign-in runs in the sidecar's own Firefox, which Picsou Desktop does not ship.
fn webview_supported(state: &AppState) -> bool {
    let base = state.connectors.base_url(BANK.service_name());
    !state.config.desktop.eq_ignore_ascii_case("true") && !base.is_empty() && !is_native_url(base)
}

fn status_of(state: &AppState, session: &SidecarSession) -> SessionStatusResponse {
    SessionStatusResponse::of(session).with_webview_supported(webview_supported(state))
}

/// One Firefox profile per member, so a device XTB trusts stays known.
fn profile_key(member_id: i64) -> String {
    format!("member-{member_id}")
}

#[derive(Debug, Clone)]
struct PendingLogin {
    member_id: i64,
    deadline: DateTime<Utc>,
    generation: u64,
}

#[derive(Default)]
struct LoginMaps {
    pending: HashMap<String, PendingLogin>,
    /// Bumped by a disconnect, which voids the sign-ins started before it.
    generations: HashMap<i64, u64>,
}

#[derive(Default)]
struct Logins {
    maps: Mutex<LoginMaps>,
    /// Held while a sign-in stores its session or a disconnect runs, never both.
    write: Arc<tokio::sync::Mutex<()>>,
}

impl Logins {
    fn maps(&self) -> MutexGuard<'_, LoginMaps> {
        self.maps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn generation(&self, member_id: i64) -> u64 {
        let maps = self.maps();
        maps.generations.get(&member_id).copied().unwrap_or(0)
    }

    fn evict_expired(&self, now: DateTime<Utc>) -> usize {
        let mut maps = self.maps();
        let before = maps.pending.len();
        maps.pending.retain(|_, p| p.deadline > now);
        before - maps.pending.len()
    }

    fn remove(&self, process_id: &str) -> Option<PendingLogin> {
        self.maps().pending.remove(process_id)
    }

    fn owned(
        &self,
        process_id: &str,
        member_id: i64,
        now: DateTime<Utc>,
    ) -> Result<PendingLogin, SyncError> {
        self.maps()
            .pending
            .get(process_id)
            .filter(|p| p.member_id == member_id && p.deadline > now)
            .cloned()
            .ok_or_else(attempt_expired)
    }

    fn require_generation(&self, member_id: i64, generation: u64) -> Result<(), SyncError> {
        if self.generation(member_id) == generation {
            Ok(())
        } else {
            Err(attempt_expired())
        }
    }
}

fn attempt_expired() -> SyncError {
    error(
        SidecarErrorCode::AuthAttemptExpired,
        "XTB sign-in attempt expired",
    )
}

fn logins(state: &AppState) -> Arc<Logins> {
    state.connectors.jobs.local::<Logins>("xtb-webview")
}

/// The scheduled sweep of abandoned sign-ins.
pub fn evict_expired_pending_logins(state: &AppState) -> usize {
    logins(state).evict_expired(state.clock.now())
}

/// Held while a removal runs, so no sign-in stores its session in between.
pub async fn write_lock_owned(state: &AppState) -> tokio::sync::OwnedMutexGuard<()> {
    Arc::clone(&logins(state).write).lock_owned().await
}

/// Voids the member's sign-ins in flight; the caller holds the write lock. Returns the browsers
/// they left open, for [`close_logins`].
pub fn forget_member(state: &AppState, member_id: i64) -> Vec<String> {
    let logins = logins(state);
    let mut maps = logins.maps();
    *maps.generations.entry(member_id).or_insert(0) += 1;
    let open = maps
        .pending
        .iter()
        .filter(|(_, p)| p.member_id == member_id)
        .map(|(id, _)| id.clone())
        .collect();
    maps.pending.retain(|_, p| p.member_id != member_id);
    open
}

/// Once the connection is removed: closes its browsers, then deletes the member's Firefox profile.
pub async fn close_logins(state: &AppState, member_id: i64, process_ids: Vec<String>) {
    for process_id in process_ids {
        cancel_remote(state, &process_id).await;
    }
    // Best effort: `reconcile_remote_profiles` retries it later.
    remote_post(
        state,
        "/remote/forget",
        &json!({ "profileKey": profile_key(member_id) }),
    )
    .await;
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebviewStartResponse {
    process_id: String,
    status: String,
    remote_view: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct WebviewStartRequest {
    pub viewport: Option<Viewport>,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebviewStatusResponse {
    status: String,
    error_code: Option<SidecarErrorCode>,
    session: Option<SessionStatusResponse>,
}

impl WebviewStatusResponse {
    fn of(status: &str) -> Self {
        Self {
            status: status.to_owned(),
            error_code: None,
            session: None,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct WebviewCancelResponse {
    cancelled: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct RemoteStart {
    process_id: Option<String>,
    status: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct RemoteStatus {
    status: Option<String>,
    session_state: Option<String>,
    error_code: Option<String>,
}

fn require_webview(state: &AppState) -> AppResult<()> {
    if webview_supported(state) {
        Ok(())
    } else {
        Err(AppError::NotFound(
            "XTB sign-in is not available: no sidecar is configured".to_owned(),
        ))
    }
}

fn client(state: &AppState) -> SidecarClient {
    SidecarClient::new(state, BANK, SidecarErrorCode::AuthAttemptExpired)
}

fn http(state: &AppState) -> SidecarHttp {
    SidecarHttp::new(state, BANK.service_name(), BANK.label())
}

fn template() -> SyncTemplate<Strategy> {
    SyncTemplate::new(BANK, Strategy, true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
enum Kind {
    Trading,
    Pea,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PositionData {
    symbol: String,
    name: String,
    quantity: Decimal,
    /// In the currency the instrument is quoted in, like `price`.
    average_open_price: Decimal,
    price: Decimal,
    /// In the currency of the account.
    market_value: Decimal,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountData {
    external_id: String,
    kind: Kind,
    currency: String,
    total_value: Decimal,
    cash: Decimal,
    positions: Vec<PositionData>,
    snapshot_complete: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct PreparedPosition {
    ticker: String,
    name: String,
    quantity: Decimal,
    value_eur: Decimal,
    cost_eur: Option<Decimal>,
}

pub struct PreparedAccount {
    external_id: String,
    name: String,
    account_type: AccountType,
    balance_eur: Decimal,
    cash_eur: Decimal,
    positions: Vec<PreparedPosition>,
}

impl PreparedAccount {
    fn is_empty(&self) -> bool {
        self.balance_eur.is_zero() && self.cash_eur.is_zero() && self.positions.is_empty()
    }

    /// Cash plus each line's cost; the balance itself as soon as one line has none.
    fn invested_eur(&self) -> Decimal {
        self.positions
            .iter()
            .map(|p| p.cost_eur)
            .sum::<Option<Decimal>>()
            .map_or(self.balance_eur, |cost| self.cash_eur + cost)
    }
}

pub struct Strategy;

#[async_trait]
impl SyncStrategy for Strategy {
    type Prepared = Vec<PreparedAccount>;

    async fn fetch(&self, state: &AppState, job: &SyncJob) -> JobResult<Vec<PreparedAccount>> {
        let fetched: Vec<AccountData> = job
            .read_snapshot(state, || async {
                client(state)
                    .post_for_list(
                        "/accounts",
                        &json!({ "sessionState": job.plain_state }),
                        ACCOUNTS_TIMEOUT,
                        "Could not fetch the XTB portfolio",
                        SidecarErrorCode::PortfolioIncomplete,
                        "XTB returned no account",
                    )
                    .await
            })
            .await?;
        let rates = euro_rates(state, &fetched).await?;
        Ok(prepare_accounts(fetched, &rates)?)
    }

    async fn commit(
        &self,
        state: &AppState,
        conn: &mut DbHandle<'_>,
        _session: &mut SidecarSession,
        job: &SyncJob,
        prepared: &Vec<PreparedAccount>,
        synced_at: DateTime<Utc>,
    ) -> JobResult<()> {
        for account in prepared {
            write_account(state, conn, account, job.member_id, synced_at).await?;
        }
        Ok(())
    }

    fn describe(&self, prepared: &Vec<PreparedAccount>) -> String {
        format!("accounts={}", prepared.len())
    }
}

fn invalid(message: &str) -> SyncError {
    error(SidecarErrorCode::InvalidData, message)
}

/// EUR per unit of each account currency. A missing rate stops the import: a foreign amount
/// written as euros would be a wrong balance.
async fn euro_rates(
    state: &AppState,
    accounts: &[AccountData],
) -> Result<HashMap<String, Decimal>, SyncError> {
    let prices = &*state.ledger.prices;
    let mut rates = HashMap::from([("EUR".to_owned(), Decimal::ONE)]);
    let foreign: HashSet<&str> = accounts
        .iter()
        .map(|a| a.currency.as_str())
        .filter(|c| *c != "EUR")
        .collect();
    prefetch_rates(prices, state.clock.today(), foreign.iter().copied()).await;
    for currency in foreign {
        let rate = prices
            .fx_rate_eur(currency)
            .await
            .filter(|r| *r > Decimal::ZERO)
            .ok_or_else(|| {
                error(
                    SidecarErrorCode::UpstreamUnavailable,
                    "No euro rate for the currency of an XTB account",
                )
            })?;
        rates.insert(currency.to_owned(), rate);
    }
    Ok(rates)
}

fn prepare_accounts(
    fetched: Vec<AccountData>,
    rates: &HashMap<String, Decimal>,
) -> Result<Vec<PreparedAccount>, SyncError> {
    let mut seen = HashSet::new();
    fetched
        .into_iter()
        .map(|account| {
            if !account.snapshot_complete {
                return Err(error(
                    SidecarErrorCode::PortfolioIncomplete,
                    "XTB returned an incomplete portfolio",
                ));
            }
            let number = account.external_id.strip_prefix(BANK.id_prefix());
            if number.is_none_or(|n| n.trim().is_empty())
                || account.external_id.len() > 100
                || !seen.insert(account.external_id.clone())
            {
                return Err(invalid("XTB returned an invalid account identifier"));
            }
            let rate = *rates
                .get(&account.currency)
                .ok_or_else(|| invalid("XTB returned an invalid account currency"))?;
            let (name, account_type) = match (account.kind, account.currency.as_str()) {
                (Kind::Pea, _) => ("PEA XTB".to_owned(), AccountType::Pea),
                (Kind::Trading, "EUR") => ("XTB".to_owned(), AccountType::CompteTitres),
                (Kind::Trading, currency) => (format!("XTB {currency}"), AccountType::CompteTitres),
            };
            Ok(PreparedAccount {
                name,
                account_type,
                balance_eur: to_eur(account.total_value, rate)?,
                cash_eur: to_eur(account.cash, rate)?,
                positions: prepare_positions(account.positions, rate)?,
                external_id: account.external_id,
            })
        })
        .collect()
}

fn to_eur(amount: Decimal, rate: Decimal) -> Result<Decimal, SyncError> {
    amount
        .checked_mul(rate)
        .ok_or_else(|| invalid("XTB returned an amount out of range"))
}

fn prepare_positions(
    raw: Vec<PositionData>,
    rate: Decimal,
) -> Result<Vec<PreparedPosition>, SyncError> {
    let mut positions: Vec<PreparedPosition> = Vec::with_capacity(raw.len());
    for position in raw {
        let ticker = market_ticker(&position.symbol);
        if position.quantity <= Decimal::ZERO || ticker.is_empty() || ticker.len() > 30 {
            return Err(invalid("XTB returned an invalid position"));
        }
        let value_eur = to_eur(position.market_value, rate)?;
        // Both prices are in the instrument's currency: their ratio needs no exchange rate.
        let cost_eur = position
            .average_open_price
            .checked_div(position.price)
            .and_then(|ratio| ratio.checked_mul(value_eur));
        match positions.iter_mut().find(|p| p.ticker == ticker) {
            Some(same) => {
                same.quantity += position.quantity;
                same.value_eur += value_eur;
                same.cost_eur = sum_complete(same.cost_eur, cost_eur);
            }
            None => positions.push(PreparedPosition {
                name: limit(Some(&position.name), 100, &ticker),
                ticker,
                quantity: position.quantity,
                value_eur,
                cost_eur,
            }),
        }
    }
    Ok(positions)
}

/// XTB suffixes a symbol with the country of its exchange, where the price sources name the
/// exchange. XTB gives no ISIN, so an exchange missing here keeps XTB's symbol and XTB's price.
const EXCHANGES: &[(&str, &str)] = &[
    ("BE", ".BR"),
    ("CH", ".SW"),
    ("CZ", ".PR"),
    ("DE", ".DE"),
    ("DK", ".CO"),
    ("ES", ".MC"),
    ("FI", ".HE"),
    ("FR", ".PA"),
    ("IT", ".MI"),
    ("NL", ".AS"),
    ("NO", ".OL"),
    ("PL", ".WA"),
    ("PT", ".LS"),
    ("SE", ".ST"),
    ("UK", ".L"),
    ("US", ""),
];

fn market_ticker(symbol: &str) -> String {
    let symbol = symbol.trim().to_uppercase();
    symbol
        .rsplit_once('.')
        .and_then(|(ticker, country)| {
            let (_, suffix) = EXCHANGES.iter().find(|(code, _)| *code == country)?;
            Some(format!("{ticker}{suffix}"))
        })
        .unwrap_or(symbol)
}

async fn write_account(
    state: &AppState,
    conn: &mut DbHandle<'_>,
    data: &PreparedAccount,
    member_id: i64,
    synced_at: DateTime<Utc>,
) -> JobResult<()> {
    // XTB opens a trading account with every PEA. One that never held anything is not imported.
    if data.is_empty()
        && accounts::find_by_external_id_and_member(&mut *conn, &data.external_id, member_id)
            .await?
            .is_none()
    {
        return Ok(());
    }
    let drafts: Vec<HoldingDraft> = data
        .positions
        .iter()
        .map(|p| HoldingDraft {
            ticker: p.ticker.clone(),
            name: Some(p.name.clone()),
            quantity: p.quantity,
            average_buy_in: p.cost_eur.map(|cost| (cost / p.quantity).round_dp(8)),
            current_price: Some((p.value_eur / p.quantity).round_dp(8)),
            quote_currency: Some("EUR".to_owned()),
            provider_value_eur: Some(p.value_eur),
            provider_pnl_eur: p.cost_eur.map(|cost| p.value_eur - cost),
            last_synced_at: Some(synced_at),
            ..HoldingDraft::default()
        })
        .collect();
    let account = PortfolioAccount {
        external_id: &data.external_id,
        name: &data.name,
        account_type: data.account_type,
        provider: PROVIDER,
        color: if data.account_type == AccountType::Pea {
            "#10b981"
        } else {
            "#3b82f6"
        },
        balance_eur: data.balance_eur,
        cash_balance: Some(data.cash_eur),
        invested_eur: data.invested_eur(),
    };
    portfolio::write(state, conn, member_id, &account, &drafts, synced_at).await?;
    Ok(())
}

pub async fn queue_sync(state: &AppState, member_id: i64) -> AppResult<SessionStatusResponse> {
    Ok(status_of(
        state,
        &template().queue(state, member_id, false).await?,
    ))
}

pub async fn get_status(state: &AppState, member_id: i64) -> AppResult<SessionStatusResponse> {
    Ok(match template().find(state, member_id).await? {
        Some(found) => status_of(state, &found),
        None => SessionStatusResponse::inactive().with_webview_supported(webview_supported(state)),
    })
}

pub async fn clear_session(state: &AppState, member_id: i64) -> AppResult<()> {
    let open = {
        let _write = write_lock_owned(state).await;
        let open = forget_member(state, member_id);
        template().clear(state, member_id).await?;
        open
    };
    close_logins(state, member_id, open).await;
    Ok(())
}

/// A call whose failure changes nothing for the member: logged without the sidecar's text.
async fn remote_post(state: &AppState, path: &str, body: &Value) -> Option<Value> {
    if !webview_supported(state) {
        return None;
    }
    let sent = http(state)
        .send(http::Method::POST, path, Some(body), WEBVIEW_TIMEOUT)
        .await;
    let problem = match sent {
        Ok(response) if response.is_success() => {
            return Some(response.json().unwrap_or_default());
        }
        Ok(response) => response.status.as_str().to_owned(),
        Err(CallError::Unauthorized(_)) => "key refused".to_owned(),
        Err(CallError::Timeout) => "timeout".to_owned(),
        Err(CallError::Unreachable | CallError::Transport(_)) => "unreachable".to_owned(),
    };
    tracing::warn!("XTB remote browser call failed ({problem})");
    None
}

async fn cancel_remote(state: &AppState, process_id: &str) {
    remote_post(state, &format!("/remote/cancel/{process_id}"), &json!({})).await;
}

/// Deletes the Firefox profiles of members without an XTB session, the ones a failed
/// [`close_logins`] left. The keep list comes from the database only: when that query fails
/// nothing is sent, because an empty list would delete every profile.
pub async fn reconcile_remote_profiles(state: &AppState) -> Option<u64> {
    if !webview_supported(state) {
        return None;
    }
    let members: Vec<i64> =
        crate::db::query_scalar("SELECT member_id FROM sidecar_session WHERE bank = $1")
            .bind(BANK.as_str())
            .fetch_all(&state.db)
            .await
            .inspect_err(|e| tracing::warn!("XTB profile reconcile skipped: {e}"))
            .ok()?;
    let keep: Vec<String> = members.into_iter().map(profile_key).collect();
    let answer = remote_post(state, "/remote/reconcile", &json!({ "keep": keep })).await?;
    answer.get("deleted").and_then(Value::as_u64)
}

/// Every refusal is a 404, so another member's id is indistinguishable from an unknown one.
pub fn authorize_remote_view(state: &AppState, process_id: &str, member_id: i64) -> AppResult<()> {
    require_webview(state)?;
    logins(state)
        .owned(process_id, member_id, state.clock.now())
        .map(|_| ())
        .map_err(|_| AppError::NotFound("XTB sign-in attempt not found".to_owned()))
}

/// The sidecar's WebSocket endpoint of the attempt's display, and the key it expects.
pub fn remote_view_target(state: &AppState, process_id: &str) -> (String, Option<String>) {
    let base = remote_view::websocket_url(state.connectors.base_url(BANK.service_name()));
    (
        format!("{base}/remote/view/{process_id}"),
        state.connectors.api_key().map(str::to_owned),
    )
}

pub async fn start_webview(
    state: &AppState,
    member_id: i64,
    viewport: Option<Viewport>,
) -> AppResult<WebviewStartResponse> {
    require_webview(state)?;
    let logins = logins(state);
    let generation = logins.generation(member_id);
    let mut body = json!({ "profileKey": profile_key(member_id) });
    if let Some(viewport) = viewport {
        body["viewport"] = json!(viewport);
    }
    let started: RemoteStart = client(state)
        .post(
            "/remote/start",
            &body,
            WEBVIEW_TIMEOUT,
            "Could not start the XTB sign-in",
            None,
        )
        .await?;
    let process_id = clean(started.process_id.as_deref()).ok_or_else(|| {
        error(
            SidecarErrorCode::UpstreamFormatChanged,
            "The XTB sidecar did not return a process identifier",
        )
    })?;
    let registered = {
        let _write = logins.write.lock().await;
        logins.require_generation(member_id, generation).map(|()| {
            let now = state.clock.now();
            logins.evict_expired(now);
            logins.maps().pending.insert(
                process_id.clone(),
                PendingLogin {
                    member_id,
                    deadline: now + chrono::Duration::seconds(ATTEMPT_SECONDS),
                    generation,
                },
            );
        })
    };
    if let Err(disconnected) = registered {
        cancel_remote(state, &process_id).await;
        return Err(disconnected.into());
    }
    Ok(WebviewStartResponse {
        process_id,
        status: started.status.unwrap_or_else(|| "WAITING_LOGIN".to_owned()),
        remote_view: true,
    })
}

pub async fn poll_webview_status(
    state: &AppState,
    process_id: &str,
    member_id: i64,
) -> AppResult<WebviewStatusResponse> {
    const FAILURE: &str = "Could not read the XTB sign-in status";
    require_webview(state)?;
    let logins = logins(state);
    let attempt = logins.owned(process_id, member_id, state.clock.now())?;
    let c = client(state);
    let raw = http(state)
        .send::<()>(
            http::Method::GET,
            &format!("/remote/status/{process_id}"),
            None,
            WEBVIEW_TIMEOUT,
        )
        .await
        .map_err(|e| c.map_call_error(FAILURE, e))?;
    if !raw.is_success() {
        if matches!(
            raw.status,
            http::StatusCode::GONE | http::StatusCode::NOT_FOUND
        ) {
            logins.remove(process_id);
        }
        return Err(c.map_status(FAILURE, &raw, None).into());
    }
    let remote: RemoteStatus = c.decode(FAILURE, &raw)?.unwrap_or_default();
    match remote.status.as_deref() {
        Some(status @ ("WAITING_LOGIN" | "FETCHING")) => Ok(WebviewStatusResponse::of(status)),
        Some("DONE") => {
            finish_login(state, &logins, process_id, &attempt, remote.session_state).await
        }
        Some("CANCELLED") => {
            logins.remove(process_id);
            Ok(WebviewStatusResponse::of("CANCELLED"))
        }
        Some("FAILED") => {
            logins.remove(process_id);
            Ok(WebviewStatusResponse {
                error_code: Some(
                    BANK.parse(remote.error_code.as_deref())
                        .unwrap_or(SidecarErrorCode::UpstreamUnavailable),
                ),
                ..WebviewStatusResponse::of("FAILED")
            })
        }
        _ => {
            logins.remove(process_id);
            Err(error(
                SidecarErrorCode::UpstreamFormatChanged,
                "The XTB sidecar returned an unexpected sign-in status",
            )
            .into())
        }
    }
}

/// Stores the session the sidecar delivers once, and queues the first import.
async fn finish_login(
    state: &AppState,
    logins: &Logins,
    process_id: &str,
    attempt: &PendingLogin,
    session_state: Option<String>,
) -> AppResult<WebviewStatusResponse> {
    let member_id = attempt.member_id;
    let Some(plain_state) = session_state.filter(|s| !s.trim().is_empty()) else {
        logins.remove(process_id);
        return Err(invalid("The XTB sign-in did not return a session").into());
    };
    let job = {
        let _write = logins.write.lock().await;
        logins.require_generation(member_id, attempt.generation)?;
        // None: a concurrent poll already stored it.
        if logins.remove(process_id).is_some() {
            let mut tx = state.db.begin().await?;
            let job = template()
                .insert_queued(
                    state,
                    &mut tx.as_handle(),
                    member_id,
                    plain_state,
                    false,
                    |_| Ok(()),
                )
                .await?;
            tx.commit().await?;
            Some(job)
        } else {
            None
        }
    };
    let session = get_status(state, member_id).await?;
    if let Some(job) = job {
        template().submit(state, job)?;
    }
    Ok(WebviewStatusResponse {
        session: Some(session),
        ..WebviewStatusResponse::of("SYNCING")
    })
}

pub async fn cancel_webview(
    state: &AppState,
    process_id: &str,
    member_id: i64,
) -> WebviewCancelResponse {
    let logins = logins(state);
    let cancelled = logins
        .owned(process_id, member_id, state.clock.now())
        .is_ok()
        && logins.remove(process_id).is_some();
    if cancelled {
        cancel_remote(state, process_id).await;
    }
    WebviewCancelResponse { cancelled }
}

pub async fn recover_interrupted_syncs(state: &AppState) -> sqlx::Result<u64> {
    template().recover_interrupted(state).await
}

pub async fn resync_reporting(state: &AppState, member_id: i64) -> SourceSyncResult {
    template().resync_reporting(state, member_id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbols_take_the_exchange_suffix_the_price_sources_use() {
        for (symbol, ticker) in [
            ("AIR.FR", "AIR.PA"),
            ("vwce.de", "VWCE.DE"),
            ("AAPL.US", "AAPL"),
            ("ABC.XX", "ABC.XX"),
            ("GOLD", "GOLD"),
        ] {
            assert_eq!(market_ticker(symbol), ticker);
        }
    }

    fn position(symbol: &str, open: i64, price: i64, value: i64) -> PositionData {
        PositionData {
            symbol: symbol.to_owned(),
            name: "Example".to_owned(),
            quantity: Decimal::TWO,
            average_open_price: open.into(),
            price: price.into(),
            market_value: value.into(),
        }
    }

    #[test]
    fn a_foreign_account_is_written_in_euros() {
        let account = AccountData {
            external_id: "xtb_1".to_owned(),
            kind: Kind::Trading,
            currency: "USD".to_owned(),
            total_value: 300.into(),
            cash: 100.into(),
            // Quoted in pence, valued in dollars: the cost follows the ratio of the two prices.
            positions: vec![position("ABC.UK", 5000, 10000, 200)],
            snapshot_complete: true,
        };
        let rates = HashMap::from([("USD".to_owned(), Decimal::new(5, 1))]);

        let prepared = prepare_accounts(vec![account], &rates).expect("prepared");

        assert_eq!(prepared[0].name, "XTB USD");
        assert_eq!(prepared[0].balance_eur, Decimal::from(150));
        assert_eq!(prepared[0].cash_eur, Decimal::from(50));
        assert_eq!(prepared[0].positions[0].value_eur, Decimal::from(100));
        assert_eq!(prepared[0].positions[0].cost_eur, Some(Decimal::from(50)));
        assert_eq!(prepared[0].invested_eur(), Decimal::from(100));
    }

    #[test]
    fn a_position_without_a_price_has_no_cost() {
        let prepared = prepare_positions(
            vec![position("ABC.FR", 10, 0, 0), position("ABC.FR", 10, 10, 20)],
            Decimal::ONE,
        )
        .expect("prepared");

        assert_eq!(prepared.len(), 1, "one line per ticker");
        assert_eq!(prepared[0].quantity, Decimal::from(4));
        assert_eq!(prepared[0].cost_eur, None);
    }
}
