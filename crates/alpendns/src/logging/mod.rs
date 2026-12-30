//! Was mit dem Decision-Trace geschieht.
//!
//! Der Trace entsteht immer (ARCHITECTURE.md §2). **Hier** entscheidet sich, was
//! davon den Prozess überlebt — und nur hier dürfen Query-Namen überhaupt
//! auftauchen (B.1 Regel 3). Die vier Modi stammen aus
//! [ADR-0004](../../../docs/adr/0004-logging-default-aggregiert.md):
//!
//! | Modus | was gespeichert wird |
//! |---|---|
//! | `none` | nur globale Zähler |
//! | `aggregate` | zusätzlich Häufigkeiten in einer Zählertabelle ohne Namen; ein Name erscheint erst ab `aggregate_k` Treffern |
//! | `ring` | zusätzlich die letzten `ring_seconds` im RAM, nie auf Platte |
//! | `full` | zusätzlich strukturierte Zeilen auf Platte |
//!
//! Default ist `aggregate`. Wer `full` will, muss es hinschreiben.

pub mod counts;
pub mod ring;

use std::collections::HashMap;
use std::io::Write as _;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use hickory_proto::op::ResponseCode;
use serde::Deserialize;

use counts::Counts;
use ring::Ring;

use crate::latency::{Histogram, Percentiles};

pub fn diagnostics_filter(rust_log: Option<&str>) -> tracing_subscriber::EnvFilter {
    let base = rust_log.map(str::trim).filter(|text| !text.is_empty());
    let filter = base
        .and_then(|text| tracing_subscriber::EnvFilter::try_new(text).ok())
        .unwrap_or_else(|| tracing_subscriber::EnvFilter::new("info"));
    if base.is_some_and(|text| text.contains("hickory")) {
        return filter;
    }
    match "hickory=off".parse() {
        Ok(directive) => filter.add_directive(directive),
        Err(_) => tracing_subscriber::EnvFilter::new("off"),
    }
}
use crate::trace::Step;

/// Wie viel eine Anfrage hinterlässt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Nur Zähler. Maximum an Zurückhaltung.
    None,
    /// Zähler plus Häufigkeiten über der k-Schwelle.
    #[default]
    Aggregate,
    /// Zusätzlich ein Zeitfenster im RAM, für Fehlersuche.
    Ring,
    /// Zusätzlich eine Datei. Bewusste Entscheidung des Betreibers.
    Full,
}

impl Mode {
    /// Alle Modi. Wie bei [`crate::filter::block::BlockMode::ALL`] gibt die
    /// Metrik jeden aus, damit über mehrere Installationen sichtbar wird,
    /// welche überhaupt jemand benutzt.
    pub const ALL: [Self; 4] = [Self::None, Self::Aggregate, Self::Ring, Self::Full];

    /// Ob in diesem Modus überhaupt Namen gespeichert werden dürfen.
    pub const fn keeps_names(self) -> bool {
        matches!(self, Self::Ring | Self::Full)
    }

    /// Wie der Modus in der Konfiguration heißt.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Aggregate => "aggregate",
            Self::Ring => "ring",
            Self::Full => "full",
        }
    }
}

/// Der Hinweis, den ein Query-Log ohne Rotation verdient.
///
/// `None`, solange nichts auf Platte geht (jeder Modus außer [`Mode::Full`])
/// oder die Regel dort liegt, wo das Paket sie hinlegt. Beide Pfade sind
/// Parameter, damit der Test erfundene hineingeben kann — die Funktion fasst
/// nur an, was man ihr nennt.
///
/// **Ein Hinweis, kein Fehler.** `alpendns check` läuft als `ExecStartPre`; ein
/// Resolver, der nicht startet, weil eine logrotate-Datei fehlt, wäre die
/// schlechtere Antwort auf ein volles Log. Und es geht nicht in erster Linie um
/// die Platte: die Aufbewahrungsdauer der Namen ist die einzige
/// Privacy-Entscheidung dieses Systems, und ohne Rotation trifft sie niemand,
/// weil die Zahl in keiner Konfiguration steht (docs/OPERATIONS.md §6).
pub fn rotation_hint(
    mode: Mode,
    log_path: &std::path::Path,
    logrotate_dir: &std::path::Path,
) -> Option<String> {
    if mode != Mode::Full {
        return None;
    }
    let rule = logrotate_dir.join("alpendns");
    if rule.is_file() {
        return None;
    }
    Some(format!(
        "privacy.logging.mode is \"full\", but rotation is missing: {} \n\
         does not exist. {} grows without bound, and how long the names \n\
         inside it stay is decided by chance instead of by a setting. What \n\
         the rule has to do is in /usr/share/doc/alpendns/OPERATIONS.md.",
        rule.display(),
        log_path.display()
    ))
}

/// Woran eine Anfrage gescheitert ist.
///
/// Abgeleitet aus dem Decision-Trace, nicht getrennt mitgeführt: der Trace ist
/// die Quelle der Wahrheit dafür, warum eine Antwort so ausfiel
/// (ARCHITECTURE.md §2). Eine zweite Buchführung daneben liefe irgendwann
/// auseinander.
///
/// Seit Phase 8 stehen die Heuristiken mit darin — je eine Variante, wie es die
/// Roadmap vorgesehen hatte; Zähler, Metrik-Label und Diagramm ziehen von
/// selbst mit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockReason {
    /// Eine Blockliste hat den Namen enthalten.
    Blocklist,
    /// Eine Regex-Regel der Policy hat gepasst.
    Regex,
    /// Ein Zeitplan war aktiv.
    Schedule,
    /// Eine befristete Sperre über die API.
    TemporaryDeny,
    /// Ein Heuristik-Detektor auf `block`.
    Detector(crate::detect::Detector),
    /// Geblockt, aber kein Schritt sagt warum. Sollte nicht vorkommen und wird
    /// deshalb sichtbar gezählt statt stillschweigend einem Grund zugeschlagen.
    Other,
}

impl BlockReason {
    /// Alle Gründe. Wie [`Mode::ALL`] gibt die Metrik jeden aus, auch mit Wert
    /// null — sonst verschwindet eine Kategorie aus der Ausgabe, sobald sie
    /// gerade nicht vorkommt, und ein Diagramm darüber bekommt Lücken.
    pub const ALL: [Self; 10] = [
        Self::Blocklist,
        Self::Regex,
        Self::Schedule,
        Self::TemporaryDeny,
        Self::Detector(crate::detect::Detector::Dga),
        Self::Detector(crate::detect::Detector::Tunneling),
        Self::Detector(crate::detect::Detector::Rebinding),
        Self::Detector(crate::detect::Detector::Typosquat),
        Self::Detector(crate::detect::Detector::Nrd),
        // Steht mit in der Liste, obwohl es kein Grund ist, sondern das
        // Eingeständnis, keinen gefunden zu haben. Ohne diesen Eintrag fiele
        // der Zähler dafür stillschweigend weg — `record` sucht den Index in
        // genau dieser Liste.
        Self::Other,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Blocklist => "blocklist",
            Self::Regex => "regex",
            Self::Schedule => "schedule",
            Self::TemporaryDeny => "temporary_deny",
            Self::Detector(detector) => detector.as_str(),
            Self::Other => "other",
        }
    }

    /// Der Grund, den ein Trace nennt.
    ///
    /// Es gewinnt der zuletzt eingetragene passende Schritt: die Kette wird von
    /// außen nach innen aufgebaut, und der letzte Treffer ist der, der die
    /// Entscheidung tatsächlich herbeigeführt hat.
    pub fn from_steps(steps: &[Step]) -> Self {
        steps
            .iter()
            .rev()
            .find_map(|step| match step {
                Step::BlocklistHit { .. } => Some(Self::Blocklist),
                Step::RegexHit { .. } => Some(Self::Regex),
                Step::ScheduleHit { .. } => Some(Self::Schedule),
                Step::TemporaryDeny { .. } => Some(Self::TemporaryDeny),
                // Nur ein Detektor, der wirklich blockt. Ein `flag` steht im
                // Trace, hat die Anfrage aber nicht geblockt — ihn hier zu
                // nennen hieße, den Grund falsch zu benennen.
                Step::Detected {
                    detector, action, ..
                } if action.blocks() => Some(Self::Detector(*detector)),
                _ => None,
            })
            .unwrap_or(Self::Other)
    }
}

/// Woher die Antwort kam, so weit der Trace es sagt.
///
/// Abgeleitet aus dem Trace wie [`BlockReason`], nicht getrennt mitgeführt.
/// Die Anzeige braucht die Herkunft, um bei einem Cache-Treffer nicht "0.0 ms"
/// zu schreiben — eine Null, die wie eine sehr gute Messung aussieht.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AnswerSource {
    Cache,
    Local,
    Upstream,
    Blocked,
    /// Dieselbe Frage scheiterte kurz zuvor; der Upstream wurde nicht gefragt.
    Failed,
    /// Kein Schritt im Trace sagt, wie geantwortet wurde.
    Unknown,
}

impl AnswerSource {
    /// Der letzte einschlägige Schritt gewinnt: die Kette wird von außen nach
    /// innen aufgebaut, und was zuletzt eingetragen wurde, hat die Antwort
    /// tatsächlich herbeigeführt.
    pub fn from_steps(steps: &[Step]) -> Self {
        steps
            .iter()
            .rev()
            .find_map(|step| match step {
                Step::CacheHit { .. } => Some(Self::Cache),
                Step::LocalAnswer { .. } => Some(Self::Local),
                Step::UpstreamUsed { .. } => Some(Self::Upstream),
                Step::Synthesized { .. } => Some(Self::Blocked),
                Step::FailureCached => Some(Self::Failed),
                _ => None,
            })
            .unwrap_or(Self::Unknown)
    }
}

/// Was über eine beantwortete Anfrage bekannt ist.
#[derive(Debug, Clone)]
pub struct QueryEvent {
    pub name: String,
    pub query_type: String,
    pub client: Arc<str>,
    pub blocked: bool,
    /// Nur gesetzt, wenn `blocked`.
    pub reason: Option<BlockReason>,
    /// Woher die Antwort kam.
    pub source: AnswerSource,
    pub rcode: ResponseCode,
    /// Die Begründungskette, schon als Text.
    pub why: Vec<String>,
    pub elapsed: Duration,
    /// Was die Heuristiken gefunden haben, sofern sichtbar (`flag` oder
    /// `block`). Leer bei allem, was nur `log` war — und bei allem, was gar
    /// nichts gefunden hat.
    pub findings: Vec<Flagged>,
}

/// Ein Fund, wie ihn API und UI sehen.
///
/// Getrennt von [`crate::detect::Finding`], weil dieses hier über die
/// HTTP-Schnittstelle geht: der Score steht als Text in der Schreibweise der
/// Konfiguration, und der Detektor als geschlossener Bezeichner.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Flagged {
    pub detector: &'static str,
    /// Wie der Detektor in der Oberfläche heißt.
    pub label: &'static str,
    /// `0.873` — dieselbe Schreibweise wie in der Konfiguration.
    pub score: String,
    pub action: &'static str,
    pub reason: String,
}

impl Flagged {
    /// Zieht die sichtbaren Funde aus einem Trace.
    ///
    /// `log` fällt heraus: die Stufe zählt mit und erscheint sonst nirgends,
    /// genau das ist ihr Zweck.
    pub fn from_steps(steps: &[Step]) -> Vec<Self> {
        steps
            .iter()
            .filter_map(|step| match step {
                Step::Detected {
                    detector,
                    score,
                    reason,
                    action,
                } if action.is_visible() => Some(Self {
                    detector: detector.as_str(),
                    label: detector.label(),
                    score: crate::detect::format_score(*score),
                    action: action.as_str(),
                    reason: reason.to_string(),
                }),
                _ => None,
            })
            .collect()
    }
}

/// So viele Ereignisse gehen je Sekunde höchstens in den Live-Strom.
///
/// Ohne diese Grenze schickt ein Lasttest den Browser in die Knie: eine
/// Nachricht je Anfrage heißt bei 20 000 Anfragen pro Sekunde 20 000 JSON-Frames
/// und ebenso viele DOM-Zeilen, von denen 19 975 im selben Moment wieder aus dem
/// Puffer fallen. Der Server verbrennt dabei CPU, die er zum Auflösen braucht.
///
/// 25 sind schnell genug, dass das Protokoll live wirkt, und langsam genug, dass
/// es lesbar bleibt — schneller kann ohnehin niemand mitlesen. Was nicht
/// durchkommt, verschwindet nicht: die nächste durchgelassene Nachricht trägt in
/// `skipped`, wie viele dazwischen lagen, damit die Sparkline weiter die
/// Wahrheit zeigt.
const STREAM_MAX_PER_SECOND: u32 = 25;

/// Was über den Live-Strom hinausgeht.
///
/// In `none` und `aggregate` bleiben Name, Client und Begründung leer: der Puls
/// ist sichtbar, der Inhalt nicht. Das ist genau der Unterschied, den ADR-0004
/// beschreibt.
#[derive(Debug, Clone, serde::Serialize)]
pub struct StreamEvent {
    pub at: String,
    pub blocked: bool,
    #[serde(rename = "type")]
    pub query_type: String,
    pub source: AnswerSource,
    pub rcode: String,
    pub ms: f64,
    /// Anfragen, die seit der letzten Nachricht ausgelassen wurden.
    ///
    /// Null im Normalbetrieb und dann nicht im JSON — das Feld kostet nur unter
    /// Last etwas, und dort trägt es die Information, die sonst fehlte.
    #[serde(skip_serializing_if = "is_zero")]
    pub skipped: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<Vec<String>>,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "Signatur von serde vorgegeben"
)]
const fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// Ein Eintrag, wie ihn API und UI sehen.
#[derive(Debug, Clone, serde::Serialize)]
pub struct LoggedQuery {
    pub at: String,
    pub name: String,
    #[serde(rename = "type")]
    pub query_type: String,
    pub client: String,
    pub blocked: bool,
    pub source: AnswerSource,
    pub rcode: String,
    pub why: Vec<String>,
    pub ms: f64,
    /// Was die Heuristiken gefunden haben. Leer, wenn nichts angeschlagen hat.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<Flagged>,
}

/// Zähler, die es in jedem Modus gibt.
#[derive(Debug, Default)]
struct Counters {
    queries: AtomicU64,
    blocked: AtomicU64,
    /// Nach RCODE, indiziert über die niederwertigen vier Bit.
    by_rcode: [AtomicU64; 16],
    /// Nach Block-Grund, in der Reihenfolge von [`BlockReason::ALL`].
    by_reason: [AtomicU64; BlockReason::ALL.len()],
}

/// Momentaufnahme der Zähler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogStats {
    pub queries: u64,
    pub blocked: u64,
    pub by_rcode: Vec<(String, u64)>,
    /// Geblockte Anfragen je Grund. Enthält jeden Grund, auch mit Wert null.
    pub by_reason: Vec<(BlockReason, u64)>,
    /// Namen im Ringpuffer. In `none` und `aggregate` immer 0.
    pub ring_entries: usize,
}

/// Eine Domain mit ihrer Häufigkeit — nur oberhalb der k-Schwelle.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TopDomain {
    pub name: String,
    pub count: u32,
    pub blocked: bool,
}

/// Die Häufigkeitsliste samt dem, was sie verschweigt.
///
/// Die verschwiegenen Anfragen werden **als Summe** ausgewiesen, nicht
/// weggelassen. Sonst ergäbe die Liste ein falsches Bild vom Verkehr: bei einem
/// frisch gestarteten Server steht fast alles unter der Schwelle, und eine
/// Ansicht, die das nicht sagt, sieht aus wie ein Server ohne Verkehr. Die
/// Summe verrät nichts über einzelne Namen — genau darin besteht der Handel
/// (ADR-0004).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TopReport {
    /// Die k-Schwelle, ab der ein Name überhaupt genannt werden darf.
    pub threshold: u32,
    pub domains: Vec<TopDomain>,
    /// Anfragen auf Namen, die die Schwelle nicht erreicht haben.
    pub below_threshold_queries: u64,
    /// Wie viele verschiedene Namen das sind.
    pub below_threshold_names: usize,
}

/// Nimmt Anfragen entgegen und behält davon, was der Modus zulässt.
#[derive(Debug)]
pub struct QueryLog {
    mode: Mode,
    aggregate_k: u32,
    counters: Counters,
    /// Antwortzeiten seit dem Start, als Summen je Eimer.
    latency: Histogram,
    counts: Mutex<Counts>,
    /// Namen, die die Schwelle überschritten haben. Vorher steht ein Name
    /// **nirgends** — das ist der ganze Punkt.
    reportable: Mutex<HashMap<String, DomainCount>>,
    ring: Mutex<Ring<LoggedQuery>>,
    /// Gepuffert, weil sonst jede beantwortete Anfrage einen `write`-Syscall
    /// kostet (Finding B3). Geflusht wird von [`run_flusher`].
    file: Option<Mutex<std::io::BufWriter<std::fs::File>>>,
    path: std::path::PathBuf,
    /// Live-Strom für die UI. Wer nicht zuhört, kostet nichts.
    events: tokio::sync::broadcast::Sender<StreamEvent>,
    /// Bezugspunkt für das Sekundenfenster des Live-Stroms.
    started: Instant,
    /// In welcher Sekunde seit [`Self::started`] das aktuelle Fenster liegt.
    stream_window: AtomicU64,
    /// Schon gesendete Nachrichten in diesem Fenster.
    stream_sent: AtomicU32,
    /// Ausgelassene Anfragen seit der letzten gesendeten Nachricht.
    stream_skipped: AtomicU64,
}

#[derive(Debug, Clone, Copy)]
struct DomainCount {
    count: u32,
    blocked: bool,
}

impl QueryLog {
    pub fn new(config: &crate::config::LoggingConfig) -> std::io::Result<Self> {
        let file = if config.mode == Mode::Full {
            if let Some(parent) = config.path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            Some(Mutex::new(std::io::BufWriter::new(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&config.path)?,
            )))
        } else {
            None
        };

        Ok(Self {
            mode: config.mode,
            aggregate_k: config.aggregate_k,
            counters: Counters::default(),
            latency: Histogram::new(),
            counts: Mutex::new(Counts::new()),
            reportable: Mutex::new(HashMap::new()),
            ring: Mutex::new(Ring::new(config.ring_seconds)),
            file,
            path: config.path.clone(),
            // Puffer für Zuhörer, die kurz nicht hinterherkommen. Wer weiter
            // zurückfällt, verliert Ereignisse — ein Live-Strom soll den Server
            // nicht bremsen.
            events: tokio::sync::broadcast::channel(256).0,
            started: Instant::now(),
            stream_window: AtomicU64::new(0),
            stream_sent: AtomicU32::new(0),
            stream_skipped: AtomicU64::new(0),
        })
    }

    pub const fn mode(&self) -> Mode {
        self.mode
    }

    /// Die k-Schwelle dieser Instanz.
    pub const fn aggregate_k(&self) -> u32 {
        self.aggregate_k
    }

    /// Ob Anfragen auf die Platte geschrieben werden.
    ///
    /// Die UI behauptet "Daten nur im RAM" — diese Behauptung muss aus dem
    /// laufenden Prozess kommen und nicht aus der Annahme, dass schon niemand
    /// `full` eingeschaltet haben wird.
    pub const fn writes_to_disk(&self) -> bool {
        self.file.is_some()
    }

    /// Median und 95-%-Wert der Antwortzeiten, oder `None` ohne Messung.
    pub fn latency(&self) -> Option<Percentiles> {
        self.latency.percentiles()
    }

    /// Nimmt eine beantwortete Anfrage auf.
    pub fn record(&self, event: &QueryEvent) {
        self.counters.queries.fetch_add(1, Ordering::Relaxed);
        self.latency.observe(event.elapsed);
        if event.blocked {
            self.counters.blocked.fetch_add(1, Ordering::Relaxed);
            let reason = event.reason.unwrap_or(BlockReason::Other);
            if let Some(index) = BlockReason::ALL.iter().position(|&r| r == reason)
                && let Some(counter) = self.counters.by_reason.get(index)
            {
                counter.fetch_add(1, Ordering::Relaxed);
            }
        }
        let rcode = usize::from(u16::from(event.rcode) & 0x0f);
        if let Some(counter) = self.counters.by_rcode.get(rcode) {
            counter.fetch_add(1, Ordering::Relaxed);
        }

        self.publish(event);

        if self.mode == Mode::None {
            return;
        }

        // Ab `aggregate`: die Häufigkeit zählt mit, der Name aber erst, wenn er
        // die Schwelle überschritten hat.
        {
            let count = self
                .counts
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .add(&event.name);
            // k = 0 wäre sonst ein stiller Weg, die Schwelle abzuschalten.
            if self.aggregate_k > 0 && count >= self.aggregate_k {
                self.reportable
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(
                        event.name.clone(),
                        DomainCount {
                            count,
                            blocked: event.blocked,
                        },
                    );
            }
        }

        if !self.mode.keeps_names() {
            return;
        }

        let entry = LoggedQuery {
            at: jiff::ZonedDateTime::now()
                .strftime("%Y-%m-%dT%H:%M:%S%:z")
                .to_string(),
            name: event.name.clone(),
            query_type: event.query_type.clone(),
            client: event.client.to_string(),
            blocked: event.blocked,
            source: event.source,
            rcode: format!("{:?}", event.rcode),
            why: event.why.clone(),
            ms: event.elapsed.as_secs_f64() * 1000.0,
            findings: event.findings.clone(),
        };

        self.ring
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Instant::now(), entry.clone());

        if let Some(file) = &self.file
            && let Ok(line) = serde_json::to_string(&entry)
        {
            let mut file = file.lock().unwrap_or_else(PoisonError::into_inner);
            // Ein Schreibfehler darf keine Anfrage scheitern lassen. In den
            // Puffer zu schreiben kostet keinen Syscall — der kommt erst, wenn
            // er voll ist oder [`Self::flush`] ihn leert.
            let _ = writeln!(file, "{line}");
        }
    }

    /// Schreibt den Puffer auf Platte.
    ///
    /// Ohne das stünde bis zu einem vollen Puffer alles im Speicher, und beim
    /// Herunterfahren ginge die letzte Füllung verloren. Ein Fehler bleibt
    /// still: er ist derselbe, den `writeln!` oben schon verschweigt, und es
    /// gibt niemanden, dem man ihn hier melden könnte.
    pub fn flush(&self) {
        let Some(file) = &self.file else {
            return;
        };
        let mut file = file.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = file.flush();
    }

    /// Wer den Live-Strom mitlesen will.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<StreamEvent> {
        self.events.subscribe()
    }

    /// Schickt das Ereignis in den Live-Strom — mit Namen nur dort, wo der
    /// Modus es zulässt.
    fn publish(&self, event: &QueryEvent) {
        if self.events.receiver_count() == 0 {
            return;
        }
        let Some(skipped) = self.stream_budget() else {
            // Zähler stehen weiter; nur die Nachricht entfällt. Das Formatieren
            // von Zeit und RCODE passiert erst hinter dieser Grenze — unter Last
            // ist genau das der teure Teil.
            return;
        };

        let detailed = self.mode.keeps_names();
        // Fehlt nur, wenn niemand mehr zuhört.
        let _ = self.events.send(StreamEvent {
            at: jiff::ZonedDateTime::now().strftime("%H:%M:%S").to_string(),
            blocked: event.blocked,
            query_type: event.query_type.clone(),
            source: event.source,
            rcode: format!("{:?}", event.rcode),
            ms: event.elapsed.as_secs_f64() * 1000.0,
            skipped,
            name: detailed.then(|| event.name.clone()),
            client: detailed.then(|| event.client.to_string()),
            why: detailed.then(|| event.why.clone()),
        });
    }

    /// Ob diese Anfrage in den Live-Strom darf.
    ///
    /// Gibt die Zahl der seit der letzten Nachricht ausgelassenen Anfragen
    /// zurück, oder `None`, wenn das Budget dieser Sekunde erschöpft ist.
    ///
    /// Bewusst ohne Sperre: unter Last läuft das hier in jedem Anfrage-Thread.
    /// Zwei Threads können dieselbe Fensterschwelle sehen und beide senden — bei
    /// einem Budget von 25 ist eine Nachricht mehr oder weniger belanglos, eine
    /// Sperre im Anfragepfad wäre es nicht (B.3 Regel 5).
    fn stream_budget(&self) -> Option<u64> {
        self.stream_budget_at(self.started.elapsed().as_secs())
    }

    /// Wie [`Self::stream_budget`], aber mit gegebener Sekunde — damit sich das
    /// Fensterverhalten ohne `sleep` prüfen lässt.
    fn stream_budget_at(&self, second: u64) -> Option<u64> {
        if self.stream_window.swap(second, Ordering::Relaxed) != second {
            self.stream_sent.store(0, Ordering::Relaxed);
        }

        if self.stream_sent.fetch_add(1, Ordering::Relaxed) >= STREAM_MAX_PER_SECOND {
            self.stream_skipped.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        Some(self.stream_skipped.swap(0, Ordering::Relaxed))
    }

    pub fn stats(&self) -> LogStats {
        let by_rcode = self
            .counters
            .by_rcode
            .iter()
            .enumerate()
            .filter_map(|(code, counter)| {
                let value = counter.load(Ordering::Relaxed);
                (value > 0).then(|| {
                    let code = u8::try_from(code).unwrap_or(0);
                    (format!("{:?}", ResponseCode::from(0, code)), value)
                })
            })
            .collect();
        let by_reason = BlockReason::ALL
            .iter()
            .enumerate()
            .map(|(index, &reason)| {
                let value = self
                    .counters
                    .by_reason
                    .get(index)
                    .map_or(0, |counter| counter.load(Ordering::Relaxed));
                (reason, value)
            })
            .collect();
        LogStats {
            queries: self.counters.queries.load(Ordering::Relaxed),
            blocked: self.counters.blocked.load(Ordering::Relaxed),
            by_rcode,
            by_reason,
            ring_entries: self
                .ring
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len(),
        }
    }

    /// Die häufigsten Domains — ausschließlich solche über der k-Schwelle.
    pub fn top_domains(&self, limit: usize) -> Vec<TopDomain> {
        self.top(limit).domains
    }

    /// Die Häufigkeitsliste mit der Summe dessen, was unter der Schwelle bleibt.
    pub fn top(&self, limit: usize) -> TopReport {
        if self.mode == Mode::None {
            // Ohne Zählung gibt es auch nichts zu verschweigen.
            return TopReport {
                threshold: self.aggregate_k,
                domains: Vec::new(),
                below_threshold_queries: 0,
                below_threshold_names: 0,
            };
        }

        let reportable = self
            .reportable
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut found: Vec<TopDomain> = reportable
            .iter()
            .map(|(name, entry)| TopDomain {
                name: name.clone(),
                count: entry.count,
                blocked: entry.blocked,
            })
            .collect();
        let named_queries: u64 = found.iter().map(|entry| u64::from(entry.count)).sum();
        let named_names = found.len();
        drop(reportable);

        found.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));
        found.truncate(limit);

        let counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        TopReport {
            threshold: self.aggregate_k,
            domains: found,
            below_threshold_queries: counts.total().saturating_sub(named_queries),
            below_threshold_names: counts.tracked().saturating_sub(named_names),
        }
    }

    /// Die jüngsten Anfragen. Leer in `none` und `aggregate`.
    pub fn recent(&self, limit: usize) -> Vec<LoggedQuery> {
        if !self.mode.keeps_names() {
            return Vec::new();
        }
        self.ring
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recent(Instant::now(), limit)
    }

    pub fn recent_on_disk(&self, limit: usize) -> Option<Vec<serde_json::Value>> {
        self.file.as_ref()?;
        self.flush();
        let tail = read_tail(&self.path, TAIL_BYTES).ok()?;
        Some(
            tail.lines()
                .rev()
                .filter_map(|line| serde_json::from_str(line).ok())
                .take(limit)
                .collect(),
        )
    }

    /// Nur die Anfragen, bei denen eine Heuristik angeschlagen hat.
    ///
    /// **Aus demselben Ringpuffer**, und das ist der Punkt: eine zweite Ablage
    /// nur für auffällige Anfragen wäre ein Query-Log unter anderem Namen und
    /// stünde neben den Zusicherungen aus ADR-0004. So gilt für die auffälligen
    /// Anfragen genau dieselbe Regel wie für alle anderen — in `none` und
    /// `aggregate` gibt es sie nicht, und nach `ring_seconds` sind sie weg.
    ///
    /// Gesucht wird über den ganzen Puffer, nicht über die letzten `limit`
    /// Einträge: auffällige Anfragen sind die seltenen, und wer zehn davon
    /// sehen will, meint zehn Funde und nicht zehn durchsuchte Zeilen.
    pub fn flagged(&self, limit: usize) -> Vec<LoggedQuery> {
        if !self.mode.keeps_names() {
            return Vec::new();
        }
        self.ring
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recent(Instant::now(), usize::MAX)
            .into_iter()
            .filter(|entry| !entry.findings.is_empty())
            .take(limit)
            .collect()
    }
}

const TAIL_BYTES: u64 = 1024 * 1024;

fn read_tail(path: &std::path::Path, max_bytes: u64) -> std::io::Result<String> {
    use std::io::{Read as _, Seek as _};
    let mut file = std::fs::File::open(path)?;
    let start = file.metadata()?.len().saturating_sub(max_bytes);
    file.seek(std::io::SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(max_bytes).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    if start == 0 {
        return Ok(text.into_owned());
    }
    Ok(text
        .split_once('\n')
        .map(|(_, rest)| rest.to_owned())
        .unwrap_or_default())
}

/// Wie oft der Puffer des Query-Logs auf Platte geht.
const FLUSH_INTERVAL: Duration = Duration::from_secs(1);

/// Leert den Puffer des Query-Logs im Takt.
///
/// Der Tausch (Finding B3): jede beantwortete Anfrage kostet keinen
/// `write`-Syscall mehr, dafür liegt beim Absturz die letzte Sekunde im
/// Speicher. Eine Sekunde Query-Log ist kein Verlust, den jemand betrauern
/// würde — eine Zeile je Anfrage im Anfragepfad dagegen kostet den Server
/// spürbar, sobald der Modus `full` eingeschaltet ist.
///
/// Beim Herunterfahren flusht nicht diese Aufgabe, sondern `main` von Hand: sie
/// wird abgebrochen, nicht abgewartet, und käme dazu nicht mehr rechtzeitig dran.
pub async fn run_flusher(log: Arc<QueryLog>, shutdown: tokio_util::sync::CancellationToken) {
    if !log.writes_to_disk() {
        // In `none`, `aggregate` und `ring` gibt es keine Datei; die Aufgabe
        // endet dann von selbst, statt jede Sekunde ins Leere zu ticken.
        return;
    }
    let mut ticker = tokio::time::interval(FLUSH_INTERVAL);
    ticker.tick().await; // der erste Tick kommt sofort
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = ticker.tick() => log.flush(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log() -> QueryLog {
        QueryLog::new(&crate::config::LoggingConfig::default()).expect("QueryLog")
    }

    /// Ein Query-Log im Modus `full`, das in ein eigenes Testverzeichnis
    /// schreibt. Zurück kommen Log, Dateipfad und Verzeichnis.
    fn disk_log(prefix: &str) -> (QueryLog, std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("Testverzeichnis");
        let path = dir.join("queries.jsonl");
        let config = crate::config::LoggingConfig {
            mode: Mode::Full,
            path: path.clone(),
            ..Default::default()
        };
        (QueryLog::new(&config).expect("QueryLog"), path, dir)
    }

    fn event(name: &str) -> QueryEvent {
        QueryEvent {
            name: name.to_owned(),
            query_type: "A".to_owned(),
            client: Arc::from("192.0.2.1"),
            blocked: false,
            reason: None,
            source: AnswerSource::Upstream,
            rcode: ResponseCode::NoError,
            why: Vec::new(),
            elapsed: Duration::from_millis(4),
            findings: Vec::new(),
        }
    }

    #[test]
    fn the_table_reads_the_file_across_a_restart() {
        let (first, path, dir) = disk_log("alpendns-logtail");
        first.record(&event("vor-dem-neustart.example"));
        first.flush();
        drop(first);

        let config = crate::config::LoggingConfig {
            mode: Mode::Full,
            path,
            ..Default::default()
        };
        let second = QueryLog::new(&config).expect("QueryLog");
        second.record(&event("danach.example"));

        assert!(
            second
                .recent(10)
                .iter()
                .all(|e| e.name != "vor-dem-neustart.example")
        );
        let names: Vec<String> = second
            .recent_on_disk(10)
            .expect("Datei lesbar")
            .iter()
            .filter_map(|entry| entry["name"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(names, ["danach.example", "vor-dem-neustart.example"]);

        assert_eq!(second.recent_on_disk(1).expect("Datei lesbar").len(), 1);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_file_is_not_read_outside_full() {
        assert!(log().recent_on_disk(10).is_none());
    }

    #[test]
    fn a_cut_or_broken_line_in_the_tail_is_skipped() {
        let dir = std::env::temp_dir().join(format!("alpendns-logcut-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("Testverzeichnis");
        let path = dir.join("queries.jsonl");
        std::fs::write(
            &path,
            "{\"name\":\"a.example\"}\n{\"name\":\"b.example\"}\n",
        )
        .expect("schreiben");

        let tail = read_tail(&path, 25).expect("lesen");
        assert_eq!(tail, "{\"name\":\"b.example\"}\n");

        std::fs::write(&path, "kaputt\n{\"name\":\"c.example\"}\n{\"na").expect("schreiben");
        let config = crate::config::LoggingConfig {
            mode: Mode::Full,
            path: path.clone(),
            ..Default::default()
        };
        let log = QueryLog::new(&config).expect("QueryLog");
        let entries = log.recent_on_disk(10).expect("Datei lesbar");
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries.first().and_then(|e| e["name"].as_str()),
            Some("c.example")
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_buffer_stays_in_memory_until_it_is_flushed() {
        // Finding B3: im Modus `full` kostete jede beantwortete Anfrage einen
        // `write`-Syscall im Anfragepfad. Der Puffer ist der Unterschied — und
        // dass er nicht liegen bleibt, ist der Flush.
        let (log, path, dir) = disk_log("alpendns-logbuffer");
        log.record(&event("beispiel.example"));

        assert_eq!(
            std::fs::read_to_string(&path).expect("lesen"),
            "",
            "die Zeile steht schon auf Platte, obwohl niemand geflusht hat"
        );

        log.flush();
        let written = std::fs::read_to_string(&path).expect("lesen");
        assert!(written.contains("beispiel.example"), "{written}");
        assert!(written.ends_with('\n'), "die Zeile ist nicht abgeschlossen");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test(start_paused = true)]
    async fn the_flusher_empties_the_buffer_on_its_tick() {
        let (log, path, dir) = disk_log("alpendns-logflusher");
        let log = Arc::new(log);
        let shutdown = tokio_util::sync::CancellationToken::new();
        let task = tokio::spawn(run_flusher(Arc::clone(&log), shutdown.clone()));

        log.record(&event("getaktet.example"));
        assert_eq!(std::fs::read_to_string(&path).expect("lesen"), "");

        tokio::time::sleep(FLUSH_INTERVAL * 2).await;
        assert!(
            std::fs::read_to_string(&path)
                .expect("lesen")
                .contains("getaktet.example"),
            "die Aufgabe flusht nicht im Takt"
        );

        shutdown.cancel();
        task.await.expect("die Aufgabe endet beim Shutdown");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test(start_paused = true)]
    async fn the_flusher_ends_when_nothing_is_written() {
        // In `aggregate` gibt es keine Datei. Eine Aufgabe, die dann jede
        // Sekunde ins Leere tickt, wäre eine, die jemand später sucht.
        let log = Arc::new(log());
        let task = tokio::spawn(run_flusher(
            Arc::clone(&log),
            tokio_util::sync::CancellationToken::new(),
        ));
        tokio::time::sleep(FLUSH_INTERVAL * 10).await;
        assert!(task.is_finished(), "die Aufgabe läuft ohne Datei weiter");
    }

    #[test]
    fn the_log_keeps_writing_after_the_file_was_truncated() {
        // Die Eigenschaft, auf der die Rotation beruht (packaging/logrotate):
        // logrotate schneidet die Datei von außen auf null zurück, während der
        // Dienst sie offen hält. Mit `append` landet die nächste Zeile wieder
        // bei Offset 0. Ohne O_APPEND bliebe der Schreibzeiger stehen, die Datei
        // wäre um eine Lücke aus Nullbytes gewachsen und läse sich wie eine
        // leere Zeile am Anfang.
        let (log, path, dir) = disk_log("alpendns-logtruncate");
        log.record(&event("vorher.example"));
        log.flush();

        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("öffnen")
            .set_len(0)
            .expect("zurückschneiden");

        log.record(&event("nachher.example"));
        log.flush();

        let written = std::fs::read_to_string(&path).expect("lesen");
        assert!(!written.contains("vorher.example"), "{written}");
        assert!(written.contains("nachher.example"), "{written}");
        assert!(
            !written.contains('\0'),
            "die Datei hat eine Lücke: {written:?}"
        );
        assert_eq!(written.lines().count(), 1, "{written}");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_stream_sends_at_most_the_budget_per_second() {
        // Eine Nachricht je Anfrage bringt jeden Browser um: bei einem Lasttest
        // sind das zehntausende JSON-Frames und ebenso viele DOM-Zeilen pro
        // Sekunde. Der Deckel sitzt hier, nicht erst im Browser — sonst kostet
        // schon das Formatieren der Nachricht den Server seine Rechenzeit.
        let log = log();
        let passed = (0..10_000)
            .filter(|_| log.stream_budget_at(0).is_some())
            .count();
        assert_eq!(passed, STREAM_MAX_PER_SECOND as usize);
    }

    #[test]
    fn the_first_message_of_a_window_reports_what_was_skipped() {
        // Ausgelassene Anfragen verschwinden nicht: die nächste durchgelassene
        // Nachricht trägt ihre Zahl mit, damit die Sparkline unter Last nicht
        // einen ruhigen Server zeigt.
        let log = log();
        for _ in 0..STREAM_MAX_PER_SECOND {
            assert_eq!(log.stream_budget_at(0), Some(0), "im Budget, nichts fehlt");
        }
        for _ in 0..900 {
            assert_eq!(log.stream_budget_at(0), None, "über dem Budget");
        }
        assert_eq!(
            log.stream_budget_at(1),
            Some(900),
            "die ausgelassenen Anfragen fehlen in der nächsten Nachricht"
        );
        assert_eq!(log.stream_budget_at(1), Some(0), "doppelt gezählt");
    }

    #[test]
    fn the_budget_starts_over_in_every_window() {
        let log = log();
        for second in 0..5 {
            let passed = (0..1_000)
                .filter(|_| log.stream_budget_at(second).is_some())
                .count();
            assert_eq!(passed, STREAM_MAX_PER_SECOND as usize, "Sekunde {second}");
        }
    }

    #[test]
    fn the_rotation_hint_appears_only_when_names_go_to_disk() {
        let dir = std::env::temp_dir().join(format!("alpendns-logrotate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("Testverzeichnis");
        let rule = dir.join("alpendns");
        let log_path = std::path::Path::new("/var/log/alpendns/queries.jsonl");

        // Ohne `full` entsteht gar keine Datei. Ein Hinweis wäre dort Lärm, und
        // Lärm in `ExecStartPre` ist der Anfang davon, dass niemand mehr
        // hinsieht.
        std::fs::remove_file(&rule).ok();
        for mode in [Mode::None, Mode::Aggregate, Mode::Ring] {
            assert!(rotation_hint(mode, log_path, &dir).is_none(), "{mode:?}");
        }

        // Mit `full` und ohne Regel: der Hinweis nennt beide Pfade, damit man
        // nicht suchen muss, welche Datei gemeint ist.
        let hint = rotation_hint(Mode::Full, log_path, &dir).expect("Hinweis ohne Regel");
        assert!(hint.contains(&rule.display().to_string()), "{hint}");
        assert!(hint.contains(&log_path.display().to_string()), "{hint}");

        // Liegt die Regel da, wo das Paket sie hinlegt, schweigt er wieder.
        std::fs::write(&rule, "# Testregel\n").expect("schreiben");
        assert!(rotation_hint(Mode::Full, log_path, &dir).is_none());

        // Und die ausgelieferte Regel zeigt auf denselben Pfad wie die Vorgabe
        // in der Konfiguration. Sonst rotiert sie ins Leere, und `missingok`
        // sagt dazu nichts — genau die Art Fehler, die ein Jahr unbemerkt
        // bleibt.
        let shipped = include_str!("../../../../packaging/logrotate/alpendns");
        let default = crate::config::LoggingConfig::default();
        assert!(
            shipped.contains(&default.path.display().to_string()),
            "die Regel im Paket nennt {} nicht",
            default.path.display()
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_block_reason_comes_from_the_last_matching_step() {
        // Die Kette wird von außen nach innen aufgebaut; entschieden hat der
        // letzte Treffer. Eine Anfrage, die erst an einer Regex hängen bleibt
        // und dann auf einer Liste steht, ist ein Listentreffer.
        let steps = [
            Step::RegexHit {
                policy: Arc::from("kinder"),
                pattern: Arc::from("^ads"),
            },
            Step::BlocklistHit {
                list: Arc::from("stevenblack"),
                line: 7,
                matched: "ads.example.com".to_owned(),
            },
        ];
        assert_eq!(BlockReason::from_steps(&steps), BlockReason::Blocklist);
    }

    #[test]
    fn the_answer_source_comes_from_the_last_matching_step() {
        let cache = [Step::CacheHit {
            ttl_left: 30,
            stale: false,
        }];
        assert_eq!(AnswerSource::from_steps(&cache), AnswerSource::Cache);

        let local = [Step::LocalAnswer {
            zone: Arc::from("lan"),
            records: 1,
        }];
        assert_eq!(AnswerSource::from_steps(&local), AnswerSource::Local);

        let upstream = [Step::UpstreamUsed {
            resolver: Arc::from("quad9"),
            rtt: Duration::from_millis(20),
        }];
        assert_eq!(AnswerSource::from_steps(&upstream), AnswerSource::Upstream);

        // Der letzte Schritt gewinnt: erst kam die Antwort, dann wurde sie
        // wegen eines Fundes verworfen.
        let blocked = [
            Step::UpstreamUsed {
                resolver: Arc::from("quad9"),
                rtt: Duration::from_millis(20),
            },
            Step::Synthesized {
                mode: crate::filter::block::BlockMode::Nxdomain,
            },
        ];
        assert_eq!(AnswerSource::from_steps(&blocked), AnswerSource::Blocked);

        let failed = [Step::FailureCached];
        assert_eq!(AnswerSource::from_steps(&failed), AnswerSource::Failed);

        let policy = [Step::PolicyApplied {
            policy: Arc::from("default"),
        }];
        assert_eq!(AnswerSource::from_steps(&policy), AnswerSource::Unknown);
    }

    #[test]
    fn the_stream_carries_type_and_source_but_no_name_in_quiet_modes() {
        // Typ und Herkunft sind Angaben über die Art der Anfrage, nicht über
        // ihren Namen. Sie dürfen auch dann durchgehen, wenn der Modus keine
        // Namen behält — sonst wäre die Anzeige im Standardmodus blind.
        let log = log();
        let mut receiver = log.subscribe();
        let mut event = event("beispiel.example");
        event.query_type = "AAAA".to_owned();
        event.source = AnswerSource::Cache;
        log.record(&event);

        let sent = receiver.try_recv().expect("Ereignis");
        assert_eq!(sent.query_type, "AAAA");
        assert_eq!(sent.source, AnswerSource::Cache);
        assert!(
            sent.name.is_none(),
            "der Modus aggregate darf keinen Namen weitergeben"
        );

        let json = serde_json::to_string(&sent).expect("JSON");
        assert!(json.contains("\"type\":\"AAAA\""), "{json}");
        assert!(json.contains("\"source\":\"cache\""), "{json}");
        assert!(!json.contains("beispiel.example"), "{json}");
    }

    #[test]
    fn the_log_reports_latency_percentiles_without_names() {
        let log = log();
        assert_eq!(log.latency(), None, "ohne Messung kein Wert");

        let mut fast = event("a.example");
        fast.elapsed = Duration::from_millis(2);
        for _ in 0..90 {
            log.record(&fast);
        }
        let mut slow = event("b.example");
        slow.elapsed = Duration::from_millis(900);
        for _ in 0..10 {
            log.record(&slow);
        }

        let percentiles = log.latency().expect("Messung");
        assert!(percentiles.p50 < Duration::from_millis(3));
        assert!(percentiles.p95 >= Duration::from_millis(900));
    }

    #[test]
    fn a_block_without_a_named_step_is_counted_as_other() {
        // Lieber sichtbar in einer Restkategorie als still einem Grund
        // zugeschlagen, der es nicht war.
        let steps = [Step::PolicyApplied {
            policy: Arc::from("default"),
        }];
        assert_eq!(BlockReason::from_steps(&steps), BlockReason::Other);
    }

    #[test]
    fn every_reason_has_a_stable_name() {
        // Die Namen stehen in Metrik-Labels und in der UI; sie sind Teil der
        // Schnittstelle, nicht bloß Debug-Ausgabe.
        let names: Vec<&str> = BlockReason::ALL.iter().map(|r| r.as_str()).collect();
        assert_eq!(
            names,
            [
                "blocklist",
                "regex",
                "schedule",
                "temporary_deny",
                "dga",
                "tunneling",
                "rebinding",
                "typosquat",
                "nrd",
                "other",
            ]
        );
        let mut seen = std::collections::HashSet::new();
        for reason in BlockReason::ALL {
            assert!(seen.insert(reason.as_str()), "{reason:?} doppelt");
        }
    }

    /// Jeder Grund, den `from_steps` liefern kann, muss in `ALL` stehen.
    ///
    /// `record` sucht den Zähler über den Index in `ALL`. Ein Grund, der dort
    /// fehlt, wird stillschweigend nicht gezählt — beim Einbau der Heuristiken
    /// ist genau das mit `Other` passiert.
    #[test]
    fn every_reason_that_can_occur_has_a_counter() {
        use crate::detect::{Action, Detector};
        let cases: Vec<Vec<Step>> = vec![
            vec![Step::BlocklistHit {
                list: Arc::from("l"),
                line: 1,
                matched: "x".to_owned(),
            }],
            vec![Step::RegexHit {
                policy: Arc::from("p"),
                pattern: Arc::from("x"),
            }],
            vec![Step::ScheduleHit {
                schedule: Arc::from("s"),
                effect: crate::trace::ScheduleEffect::BlockAllExceptAllowlist,
            }],
            vec![Step::TemporaryDeny {
                remaining: std::time::Duration::from_secs(1),
            }],
            // Leer: der Fall, für den es `Other` gibt.
            vec![],
        ];
        let mut reasons: Vec<BlockReason> = cases
            .iter()
            .map(|steps| BlockReason::from_steps(steps))
            .collect();
        for detector in Detector::ALL {
            reasons.push(BlockReason::from_steps(&[Step::Detected {
                detector,
                score: 900,
                reason: Arc::from("x"),
                action: Action::Block,
            }]));
        }
        for reason in reasons {
            assert!(
                BlockReason::ALL.contains(&reason),
                "{reason:?} kann vorkommen, steht aber nicht in ALL und wird nie gezählt"
            );
        }
    }
}
