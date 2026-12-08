//! HTTP-API und Auslieferung der Web-UI.
//!
//! Zwei getrennte Listener, weil sie verschiedene Zielgruppen haben:
//!
//! * die **API** auf `api.listen`, mit Token — sie zeigt Namen und Begründungen,
//! * die **Metriken** auf `metrics.listen`, ohne Token — ein Prometheus-Scraper
//!   schickt keinen Bearer-Header, und die Ausgabe enthält per Konstruktion
//!   keine Namen (siehe [`crate::metrics`]).
//!
//! Das API-Modul kennt die konkreten Typen der Pipeline nicht, sondern nur
//! [`StatusSource`]. Sonst wäre der ganze Router generisch über Cache-, Uhr- und
//! Backend-Typ.

pub mod block_page;
mod ui;

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::history::Bucket;
use crate::logging::{LoggedQuery, QueryLog, TopReport};
use crate::metrics::Snapshot;
use crate::policy::Explanation;

/// Was die API über den laufenden Server erfährt.
///
/// Wird vom Binary implementiert, das die konkreten Typen kennt.
pub trait StatusSource: Send + Sync + 'static {
    fn snapshot(&self) -> Snapshot;
    fn lists(&self) -> Vec<ListInfo>;
    fn policies(&self) -> Vec<PolicyInfo>;
    fn grant(&self, domain: &str, ttl: Duration);
    fn revoke(&self, domain: &str);
    fn grants(&self) -> Vec<(String, Duration)>;
    /// Der Gegenpart zu [`Self::grant`]: eine befristete Sperre. Sitzt hinter
    /// dem Knopf neben einer auffälligen Anfrage (Phase 8, Schritt 7).
    fn deny(&self, domain: &str, ttl: Duration);
    fn undeny(&self, domain: &str);
    fn denials(&self) -> Vec<(String, Duration)>;
    /// Die Zeitreihe der letzten 24 Stunden, ausschließlich aus Zählern.
    fn history(&self) -> HistoryView;
    /// Wertet einen Namen aus, ohne zu zählen oder zu speichern.
    ///
    /// Die Zähler `blocked`, `allowed` und `passed` bleiben stehen. Die
    /// Heuristiken werden trotzdem befragt, damit ein von einer Heuristik
    /// geblockter Name als geblockt erscheint; das schiebt das Tunneling-Fenster
    /// weiter und kann den prozessweiten Detektor-Zähler bewegen. Der Name
    /// selbst wird nirgends abgelegt.
    ///
    /// `client` ist der konfigurierte Name eines Clients; ohne Angabe wird aus
    /// Sicht der Loopback-Adresse ausgewertet — dieselbe Regel wie bei
    /// `alpendns policy test`.
    fn explain(&self, domain: &str, client: Option<&str>) -> Result<Explanation, String>;
}

/// Die Zeitreihe, wie die API sie ausliefert.
#[derive(Debug, Clone, Serialize)]
pub struct HistoryView {
    /// Breite eines Eimers in Sekunden.
    pub bucket_seconds: u64,
    /// Namen der Upstream-Spalten, passend zu [`Bucket::upstreams`].
    pub upstreams: Vec<String>,
    /// Ältester Eimer zuerst.
    pub buckets: Vec<Bucket>,
}

/// Eine geladene Liste.
#[derive(Debug, Clone, Serialize)]
pub struct ListInfo {
    pub name: String,
    pub entries: usize,
    pub source: String,
    /// In welchem Format sie gelesen wurde. Steht hier, damit die Metrik
    /// belegen kann, welche Formate im Feld tatsächlich vorkommen.
    pub format: String,
    /// Wann diese Fassung zuletzt geholt oder vom Server als unverändert
    /// bestätigt wurde (RFC 3339). `null`, wenn die Liste noch nie auf Platte
    /// lag.
    ///
    /// Absolut und nicht als "vor 3 Stunden": eine relative Angabe ist schon
    /// veraltet, während sie noch auf dem Schirm steht. Umrechnen kann nur der,
    /// der die Uhr kennt, die gerade gilt — der Browser.
    pub fetched_at: Option<String>,
    /// Was der Herausgeber als letzten Änderungszeitpunkt nennt, aus dem
    /// `last-modified`-Kopf (RFC 3339). `null` bei Listen aus einer
    /// Konfigurationsdatei und bei Servern, die den Kopf nicht schicken.
    ///
    /// Das zweite Feld hat einen eigenen Grund: eine Liste, die seit acht
    /// Monaten *unverändert* ist, ist ein anderes Problem als eine, die seit
    /// acht Monaten nicht *geholt* wurde. Das erste heißt, dass die Quelle
    /// nichts mehr hergibt; das zweite, dass bei uns etwas klemmt.
    pub published_at: Option<String>,
}

/// Eine konfigurierte Policy mit den Clients, für die sie gilt.
#[derive(Debug, Clone, Serialize)]
pub struct PolicyInfo {
    pub name: String,
    pub blocklists: Vec<String>,
    pub allowlists: Vec<String>,
    pub regex: usize,
    pub schedules: Vec<String>,
    pub clients: Vec<String>,
}

#[derive(Clone)]
pub struct ApiState {
    source: Arc<dyn StatusSource>,
    log: Arc<QueryLog>,
    token: Arc<str>,
}

impl std::fmt::Debug for ApiState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Ohne den Token: er hat in keinem Log etwas zu suchen.
        f.debug_struct("ApiState").finish_non_exhaustive()
    }
}

impl ApiState {
    pub fn new(source: Arc<dyn StatusSource>, log: Arc<QueryLog>, token: Arc<str>) -> Self {
        Self { source, log, token }
    }
}

/// Der Router für die API samt UI.
pub fn router(state: ApiState) -> Router {
    Router::new()
        .route("/api/status", get(status))
        .route("/api/top", get(top))
        .route("/api/history", get(history))
        .route("/api/explain", get(explain))
        .route("/api/recent", get(recent))
        .route("/api/lists", get(lists))
        .route("/api/policies", get(policies))
        .route("/api/allow", get(grants).post(grant))
        .route("/api/allow/{domain}", delete(revoke))
        .route("/api/deny", get(denials).post(deny))
        .route("/api/deny/{domain}", delete(undeny))
        .route("/api/flagged", get(flagged))
        .route("/api/events", get(events))
        // Die UI selbst braucht keinen Token: sie ist eine statische Datei und
        // fragt ihn beim ersten Aufruf ab, um ihn dann mitzuschicken.
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            authenticate,
        ))
        .merge(ui::router())
        // Nach dem Merge, damit die Köpfe auch auf der statischen Seite stehen.
        .layer(axum::middleware::from_fn(security_headers))
        .with_state(state)
}

/// Die Vertragserklärung an den Browser.
///
/// Die Seite lädt ausschließlich eigene Dateien; es gibt keinen Inline-Block
/// und keine fremde Herkunft (B.6). Deshalb steht hier weder `'unsafe-inline'`
/// noch eine Hash-Liste, die bei jeder Textänderung nachgezogen werden müsste.
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; \
                   img-src 'self' data:; connect-src 'self'; font-src 'self'; \
                   object-src 'none'; base-uri 'none'; form-action 'none'; \
                   frame-ancestors 'none'";

/// Sicherheitsköpfe für API und UI.
///
/// Der Token schützt die API; diese Köpfe schützen den Browser davor, die
/// Antworten als etwas anderes zu behandeln, als sie sind.
async fn security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

/// Der Router für den Metrik-Endpunkt, ohne Token.
pub fn metrics_router(state: ApiState, path: &str) -> Router {
    Router::new().route(path, get(metrics)).with_state(state)
}

/// Prüft den Token aus dem Authorization-Kopf.
///
/// Der Token steht **nicht** in der URL. Für den Live-Strom liest die UI den
/// `fetch`-Strom selbst und schickt denselben Kopf wie bei jedem anderen
/// Aufruf; ein Query-Parameter würde in Proxy- und Zugriffslogs landen.
async fn authenticate(
    State(state): State<ApiState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let presented = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::to_owned);
    // Vergleich in konstanter Zeit: ein Zeichen-für-Zeichen-Abbruch verrät
    // sonst über die Antwortzeit, wie weit ein Rateversuch gekommen ist.
    let ok = presented.is_some_and(|value| constant_time_eq(&value, &state.token));
    if !ok {
        return (
            StatusCode::UNAUTHORIZED,
            [(axum::http::header::WWW_AUTHENTICATE, "Bearer")],
            Json(ApiError {
                error: "Token missing or invalid".to_owned(),
            }),
        )
            .into_response();
    }
    next.run(request).await
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.bytes()
        .zip(b.bytes())
        .fold(0_u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

#[derive(Debug, Serialize)]
struct ApiError {
    error: String,
}

#[derive(Debug, Deserialize)]
struct Limit {
    limit: Option<usize>,
}

impl Limit {
    /// Nie mehr als 500 Einträge auf einmal.
    fn get(&self) -> usize {
        self.limit.unwrap_or(50).min(500)
    }
}

#[derive(Debug, Serialize)]
struct Status {
    version: &'static str,
    uptime_seconds: u64,
    logging_mode: String,
    /// Ab wie vielen Treffern ein Name überhaupt genannt werden darf.
    aggregate_k: u32,
    /// Ob der Log-Modus auf die Platte schreibt. Die UI sagt es dem Betreiber
    /// ins Gesicht, statt "nur im RAM" zu behaupten und danebenzuliegen.
    persists_to_disk: bool,
    /// Geblockte Anfragen je Grund.
    block_reasons: Vec<ReasonInfo>,
    /// Wie oft die Privacy-Mechanismen gegriffen haben — und ob sie überhaupt
    /// eingeschaltet sind. Ein Zähler von null allein sagt das nicht.
    privacy: PrivacyInfo,
    /// Was die eigene DNSSEC-Prüfung ergeben hat.
    dnssec: DnssecInfo,
    /// Die Heuristiken: was eingestellt ist und was sie gefunden haben.
    detectors: Vec<DetectorInfo>,
    /// Median und 95-%-Wert der Antwortzeiten seit dem Start.
    latency: LatencyInfo,
    queries: u64,
    blocked: u64,
    block_rate: f64,
    cache_hit_rate: f64,
    cache_entries: usize,
    list_entries: usize,
    upstreams: Vec<UpstreamInfo>,
}

#[derive(Debug, Serialize)]
struct ReasonInfo {
    reason: &'static str,
    count: u64,
}

#[derive(Debug, Serialize)]
struct PrivacyInfo {
    ecs_stripped: u64,
    padded: u64,
    case_randomized: u64,
    cookies: u64,
    enabled: PrivacySwitches,
}

/// Die Schalter aus `[privacy]`.
///
/// `case_randomization` heißt "konfiguriert ein", nicht "wirkt gerade": 0x20
/// gilt je Pool und schaltet sich bei Fehlern selbst ab. Was tatsächlich
/// geschieht, steht im Zähler daneben.
#[derive(Debug, Serialize)]
struct PrivacySwitches {
    ecs: bool,
    padding: bool,
    case_randomization: bool,
    cookies: bool,
}

/// Antwortzeiten als Millisekunden. `null`, solange nichts gemessen wurde.
#[derive(Debug, Serialize)]
struct LatencyInfo {
    p50_ms: Option<f64>,
    p95_ms: Option<f64>,
}

/// Die eigene Signaturprüfung, für den Privacy-Streifen im Kopf der UI.
#[derive(Debug, Serialize)]
struct DnssecInfo {
    /// Ob überhaupt selbst nachgerechnet wird.
    enabled: bool,
    secure: u64,
    insecure: u64,
    /// Antworten, die verworfen wurden. Die einzige Zahl hier, die im Betrieb
    /// eine Frage aufwirft — deshalb steht sie in der UI neben den anderen und
    /// nicht in einem Untermenü.
    bogus: u64,
    indeterminate: u64,
}

/// Ein Detektor, wie ihn die Oberfläche zeigt.
#[derive(Debug, Serialize)]
struct DetectorInfo {
    name: &'static str,
    label: &'static str,
    /// `off`, `log`, `flag` oder `block`.
    action: &'static str,
    /// Funde oberhalb der Schwelle, seit dem Start.
    found: u64,
}

#[derive(Debug, Serialize)]
struct UpstreamInfo {
    name: String,
    /// `dot`, `doh` oder `doq` — womit dieser Upstream gefragt wird.
    transport: &'static str,
    ok: u64,
    failed: u64,
    rtt_ms: Option<f64>,
    p50_ms: Option<f64>,
    p95_ms: Option<f64>,
    /// Wie viele Messwerte dem p50/p95 zugrunde liegen (höchstens 256).
    samples: usize,
    down: bool,
}

async fn status(State(state): State<ApiState>) -> Json<Status> {
    let snapshot = state.source.snapshot();
    #[expect(clippy::cast_precision_loss, reason = "Zählwerte weit unter 2^53")]
    let block_rate = if snapshot.log.queries == 0 {
        0.0
    } else {
        snapshot.log.blocked as f64 / snapshot.log.queries as f64
    };

    Json(Status {
        version: env!("CARGO_PKG_VERSION"),
        uptime_seconds: snapshot.uptime.as_secs(),
        logging_mode: state.log.mode().as_str().to_owned(),
        aggregate_k: state.log.aggregate_k(),
        persists_to_disk: state.log.writes_to_disk(),
        block_reasons: snapshot
            .log
            .by_reason
            .iter()
            .map(|(reason, count)| ReasonInfo {
                reason: reason.as_str(),
                count: *count,
            })
            .collect(),
        privacy: PrivacyInfo {
            ecs_stripped: snapshot.privacy.ecs_stripped,
            padded: snapshot.privacy.padded,
            case_randomized: snapshot.privacy.randomized,
            cookies: snapshot.privacy.cookies,
            enabled: PrivacySwitches {
                ecs: snapshot.privacy_settings.strip_ecs,
                padding: snapshot.privacy_settings.padding,
                case_randomization: snapshot.privacy_settings.dns0x20,
                cookies: snapshot.privacy_settings.cookies,
            },
        },
        latency: LatencyInfo {
            p50_ms: snapshot
                .latency
                .map(|value| value.p50.as_secs_f64() * 1000.0),
            p95_ms: snapshot
                .latency
                .map(|value| value.p95.as_secs_f64() * 1000.0),
        },
        dnssec: DnssecInfo {
            enabled: snapshot.dnssec_enabled,
            secure: snapshot.dnssec.secure,
            insecure: snapshot.dnssec.insecure,
            bogus: snapshot.dnssec.bogus,
            indeterminate: snapshot.dnssec.indeterminate,
        },
        detectors: crate::detect::Detector::ALL
            .iter()
            .map(|detector| DetectorInfo {
                name: detector.as_str(),
                label: detector.label(),
                action: snapshot
                    .detectors
                    .iter()
                    .find_map(|(known, action)| (known == detector).then_some(action.as_str()))
                    // Nicht eingehängt heißt aus — etwa der Typosquat-Wächter
                    // ohne Schutzliste. Die UI soll das zeigen und nicht einen
                    // Detektor behaupten, der nichts finden kann.
                    .unwrap_or("off"),
                found: snapshot
                    .detections
                    .iter()
                    .find_map(|(known, count)| (known == detector).then_some(*count))
                    .unwrap_or(0),
            })
            .collect(),
        queries: snapshot.log.queries,
        blocked: snapshot.log.blocked,
        block_rate,
        cache_hit_rate: snapshot.cache.hit_rate(),
        cache_entries: snapshot.cache_entries,
        list_entries: snapshot.policy.entries,
        upstreams: snapshot
            .upstreams
            .iter()
            .map(|upstream| UpstreamInfo {
                name: upstream.name.clone(),
                transport: upstream.scheme,
                ok: upstream.successes,
                failed: upstream.failures,
                rtt_ms: upstream.rtt.map(|rtt| rtt.as_secs_f64() * 1000.0),
                p50_ms: upstream.p50.map(|value| value.as_secs_f64() * 1000.0),
                p95_ms: upstream.p95.map(|value| value.as_secs_f64() * 1000.0),
                samples: upstream.samples,
                down: upstream.down,
            })
            .collect(),
    })
}

/// Die Häufigkeitsliste — und die Summe dessen, was sie verschweigt.
///
/// Ausgeliefert werden ausschließlich Namen über der k-Schwelle; alles darunter
/// erscheint als eine Zahl ohne Namen (ADR-0004). Die Auswahl trifft der
/// Server, nicht die UI: eine Filterung im Browser wäre keine.
async fn top(State(state): State<ApiState>, Query(limit): Query<Limit>) -> Json<TopReport> {
    Json(state.log.top(limit.get()))
}

async fn history(State(state): State<ApiState>) -> Json<HistoryView> {
    Json(state.source.history())
}

#[derive(Debug, Deserialize)]
struct ExplainRequest {
    domain: String,
    client: Option<String>,
}

/// Die Entscheidungskette für einen Namen, auf Anfrage.
///
/// Dieselbe Auswertung wie `alpendns policy test`, nur über HTTP: der Klick auf
/// eine Zeile im Protokoll fragt hier nach. Die Zähler `blocked`, `allowed` und
/// `passed` bewegen sich dabei nicht, und gespeichert wird nichts — der Name
/// kommt vom Aufrufer und geht an ihn zurück. Die Heuristiken werden befragt,
/// damit ein von einer Heuristik geblockter Name als geblockt erscheint; das
/// schiebt das Tunneling-Fenster weiter und kann den prozessweiten
/// Detektor-Zähler bewegen.
async fn explain(
    State(state): State<ApiState>,
    Query(request): Query<ExplainRequest>,
) -> Result<Json<Explanation>, (StatusCode, Json<ApiError>)> {
    state
        .source
        .explain(&request.domain, request.client.as_deref())
        .map(Json)
        .map_err(|error| (StatusCode::BAD_REQUEST, Json(ApiError { error })))
}

async fn recent(State(state): State<ApiState>, Query(limit): Query<Limit>) -> Response {
    let limit = limit.get();
    match state.log.recent_on_disk(limit) {
        Some(entries) => Json(entries).into_response(),
        None => Json(state.log.recent(limit)).into_response(),
    }
}

async fn lists(State(state): State<ApiState>) -> Json<Vec<ListInfo>> {
    Json(state.source.lists())
}

async fn policies(State(state): State<ApiState>) -> Json<Vec<PolicyInfo>> {
    Json(state.source.policies())
}

#[derive(Debug, Serialize)]
struct GrantInfo {
    domain: String,
    remaining_seconds: u64,
}

async fn grants(State(state): State<ApiState>) -> Json<Vec<GrantInfo>> {
    Json(
        state
            .source
            .grants()
            .into_iter()
            .map(|(domain, remaining)| GrantInfo {
                domain,
                remaining_seconds: remaining.as_secs(),
            })
            .collect(),
    )
}

#[derive(Debug, Deserialize)]
struct GrantRequest {
    domain: String,
    #[serde(default = "default_grant_seconds")]
    seconds: u64,
}

const fn default_grant_seconds() -> u64 {
    300
}

/// Längste befristete Freigabe. Wer länger will, gehört auf eine Allowlist —
/// sonst ist "befristet" nur ein anderes Wort für "vergessen".
const MAX_GRANT: Duration = Duration::from_secs(24 * 60 * 60);

/// Prüft Domain und Frist. Freigabe und Sperre benutzen dieselbe Prüfung —
/// zwei Kopien liefen irgendwann auseinander, und eine davon ließe dann etwas
/// durch, das die andere ablehnt.
fn parse_grant(request: &GrantRequest) -> Result<(String, Duration), (StatusCode, Json<ApiError>)> {
    let domain = request.domain.trim().trim_matches('.').to_ascii_lowercase();
    if domain.is_empty() || domain.contains(char::is_whitespace) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ApiError {
                error: format!("'{}' is not a domain name", request.domain),
            }),
        ));
    }
    let ttl = Duration::from_secs(request.seconds).min(MAX_GRANT);
    if ttl.is_zero() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ApiError {
                error: "seconds must be greater than zero".to_owned(),
            }),
        ));
    }
    Ok((domain, ttl))
}

async fn grant(
    State(state): State<ApiState>,
    Json(request): Json<GrantRequest>,
) -> Result<Json<GrantInfo>, (StatusCode, Json<ApiError>)> {
    let (domain, ttl) = parse_grant(&request)?;
    state.source.grant(&domain, ttl);
    // Kein Query-Name ins Log: eine Freigabe ist eine Konfigurationsänderung,
    // aber der Name darin ist derselbe, den B.1 Regel 3 schützt.
    tracing::info!(seconds = ttl.as_secs(), "temporary grant issued");
    Ok(Json(GrantInfo {
        domain,
        remaining_seconds: ttl.as_secs(),
    }))
}

async fn revoke(State(state): State<ApiState>, Path(domain): Path<String>) -> StatusCode {
    state.source.revoke(&domain);
    StatusCode::NO_CONTENT
}

async fn denials(State(state): State<ApiState>) -> Json<Vec<GrantInfo>> {
    Json(
        state
            .source
            .denials()
            .into_iter()
            .map(|(domain, remaining)| GrantInfo {
                domain,
                remaining_seconds: remaining.as_secs(),
            })
            .collect(),
    )
}

/// Der Gegenpart zur Freigabe: eine Domain für eine Weile sperren.
///
/// Dieselbe Frist und dieselbe Obergrenze wie bei der Freigabe, aus demselben
/// Grund: eine Sperre, die nie abläuft, gehört in eine Blockliste, wo man sie
/// wiederfindet. Was hier steht, ist eine Reaktion auf etwas, das gerade
/// aufgefallen ist.
async fn deny(
    State(state): State<ApiState>,
    Json(request): Json<GrantRequest>,
) -> Result<Json<GrantInfo>, (StatusCode, Json<ApiError>)> {
    let (domain, ttl) = parse_grant(&request)?;
    state.source.deny(&domain, ttl);
    // Kein Query-Name im Log, aus demselben Grund wie bei der Freigabe.
    tracing::info!(seconds = ttl.as_secs(), "temporary deny set");
    Ok(Json(GrantInfo {
        domain,
        remaining_seconds: ttl.as_secs(),
    }))
}

async fn undeny(State(state): State<ApiState>, Path(domain): Path<String>) -> StatusCode {
    state.source.undeny(&domain);
    StatusCode::NO_CONTENT
}

/// Die auffälligen Anfragen aus dem Ringpuffer.
///
/// **Derselbe Puffer wie `/api/recent`, und das ist der Punkt.** Eine zweite
/// Ablage nur für geflaggte Anfragen wäre ein Query-Log unter anderem Namen,
/// das die Zusicherungen aus ADR-0004 umginge: in den Modi `none` und
/// `aggregate` gibt der Ringpuffer nichts heraus, und damit gibt auch dieser
/// Endpunkt nichts heraus. Was hier fehlt, fehlt aus Absicht.
async fn flagged(
    State(state): State<ApiState>,
    Query(limit): Query<Limit>,
) -> Json<Vec<LoggedQuery>> {
    Json(state.log.flagged(limit.get()))
}

/// Live-Strom der Anfragen.
async fn events(
    State(state): State<ApiState>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, std::convert::Infallible>>> {
    let mut receiver = state.log.subscribe();
    let stream = async_stream::stream! {
        loop {
            match receiver.recv().await {
                Ok(event) => {
                    if let Ok(json) = serde_json::to_string(&event) {
                        yield Ok(Event::default().data(json));
                    }
                }
                // Der Zuhörer kam nicht hinterher; weitermachen statt abbrechen.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    };
    Sse::new(stream).keep_alive(axum::response::sse::KeepAlive::default())
}

async fn metrics(State(state): State<ApiState>) -> Response {
    let text = crate::metrics::render(&state.source.snapshot());
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        text,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_comparison_does_not_short_circuit() {
        assert!(constant_time_eq("geheim", "geheim"));
        assert!(!constant_time_eq("geheim", "geheiM"));
        assert!(!constant_time_eq("geheim", "geheim2"));
        assert!(!constant_time_eq("", "x"));
        assert!(constant_time_eq("", ""));
    }

    #[test]
    fn the_limit_is_capped() {
        assert_eq!(Limit { limit: None }.get(), 50);
        assert_eq!(Limit { limit: Some(10) }.get(), 10);
        assert_eq!(
            Limit {
                limit: Some(100_000)
            }
            .get(),
            500
        );
    }

    #[test]
    fn the_debug_output_hides_the_token() {
        let state = ApiState {
            source: Arc::new(Dummy),
            log: Arc::new(
                QueryLog::new(&crate::config::LoggingConfig::default()).expect("QueryLog"),
            ),
            token: Arc::from("streng-geheim"),
        };
        assert!(
            !format!("{state:?}").contains("streng-geheim"),
            "der Token steht im Debug-Ausdruck"
        );
    }

    struct Dummy;
    impl StatusSource for Dummy {
        fn snapshot(&self) -> Snapshot {
            unimplemented!("nicht benutzt")
        }
        fn lists(&self) -> Vec<ListInfo> {
            Vec::new()
        }
        fn policies(&self) -> Vec<PolicyInfo> {
            Vec::new()
        }
        fn grant(&self, _domain: &str, _ttl: Duration) {}
        fn revoke(&self, _domain: &str) {}
        fn grants(&self) -> Vec<(String, Duration)> {
            Vec::new()
        }
        fn deny(&self, _domain: &str, _ttl: Duration) {}
        fn undeny(&self, _domain: &str) {}
        fn denials(&self) -> Vec<(String, Duration)> {
            Vec::new()
        }
        fn history(&self) -> HistoryView {
            HistoryView {
                bucket_seconds: 300,
                upstreams: Vec::new(),
                buckets: Vec::new(),
            }
        }
        fn explain(&self, _domain: &str, _client: Option<&str>) -> Result<Explanation, String> {
            unimplemented!("nicht benutzt")
        }
    }
}
