//! Binary: Argumente, Konfiguration, Laufzeit, Signale, Shutdown.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use alpendns::api::block_page::BlockPageSource;
use alpendns::api::{ApiState, HistoryView, ListInfo, PolicyInfo, StatusSource};
use alpendns::caching::CachingBackend;
use alpendns::clock::{SystemClock, SystemWallClock};
use alpendns::config::Config;
use alpendns::filter::Lists;
use alpendns::filter::source::{Age, Loader};
use alpendns::history::{History, Sample};
use alpendns::local::LocalBackend;
use alpendns::logging::QueryLog;
use alpendns::policy::{Blueprint, Engine, Explanation, PolicyBackend};
use alpendns::privacy;
use alpendns::ratelimit::RateLimiter;
use alpendns::reload::PolicySource;
use alpendns::resolve::Failover;
use alpendns::router::ZoneRouter;
use alpendns::server::{Server, TcpStats};
use alpendns::upstream::odoh::{OdohBackend, OdohTransport};
use alpendns::upstream::pool::{Pool, Upstream};
use alpendns::upstream::transport::Transport;
use alpendns::upstream::{Encrypted, ForwardBackend};
use anyhow::Context as _;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Abstand, in dem die Cache-Bilanz im Log erscheint.
///
/// Fünf Minuten sind ein Kompromiss: oft genug, um beim Zusehen etwas zu sehen,
/// selten genug, dass ein Dauerbetrieb das Log nicht zumüllt. Die Werte stehen
/// über den Metrik-Endpunkt und `/api/status` bereit.
const STATS_INTERVAL: Duration = Duration::from_secs(300);

/// Wohin das Paket die logrotate-Regel legt (`packaging/logrotate/`).
const LOGROTATE_DIR: &str = "/etc/logrotate.d";

/// Woran `systemd-timesyncd` vermerkt, dass es die Uhr gestellt hat.
///
/// Aus `systemd-time-wait-sync.service(8)`: „The presence of this file indicates
/// to this service that the system clock has been synchronized." Geschrieben
/// wird sie von `systemd-timesyncd` selbst, nicht von `systemd-time-wait-sync` —
/// sie liegt deshalb auch dann da, wenn jenes gar nicht läuft.
const TIME_SYNC_MARKER: &str = "/run/systemd/timesync/synchronized";

const USAGE: &str = "alpendns — privacy-focused DNS server

Usage:
  alpendns -c <file>
      Start the server with this configuration

  alpendns -c <file> check
      Checks the configuration and the directories without starting the
      server. Exit 0 means: this start will not fail on the configuration.
      Runs as ExecStartPre in the systemd unit.

  alpendns -c <file> policy test <domain> [--client <name>]
      Shows how this domain would be decided for this client, with the
      full reasoning. Without --client the default policy applies.

Options:
  -c, --config <file>    Path to the configuration file (required)
  -h, --help             This help
  -V, --version          Print the version
";

enum Args {
    Run(PathBuf),
    Check(PathBuf),
    PolicyTest {
        config: PathBuf,
        domain: String,
        client: Option<String>,
    },
    Print(String),
}

fn parse_args() -> anyhow::Result<Args> {
    let mut config = None;
    let mut rest: Vec<String> = Vec::new();
    let mut client = None;
    let mut args = std::env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Args::Print(USAGE.to_owned())),
            "-V" | "--version" => {
                return Ok(Args::Print(format!(
                    "alpendns {}\n",
                    env!("CARGO_PKG_VERSION")
                )));
            }
            "-c" | "--config" => {
                config = Some(PathBuf::from(
                    args.next()
                        .context("-c/--config expects a path as its argument")?,
                ));
            }
            "--client" => {
                client = Some(args.next().context("--client expects a client name")?);
            }
            other if other.starts_with('-') => {
                anyhow::bail!("unknown option '{other}'\n\n{USAGE}")
            }
            other => rest.push(other.to_owned()),
        }
    }

    let config = config.context(format!("no configuration given\n\n{USAGE}"))?;
    match rest.as_slice() {
        [] => Ok(Args::Run(config)),
        [command] if command == "check" => Ok(Args::Check(config)),
        [command, action, domain] if command == "policy" && action == "test" => {
            Ok(Args::PolicyTest {
                config,
                domain: domain.clone(),
                client,
            })
        }
        _ => anyhow::bail!("unknown subcommand\n\n{USAGE}"),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // Vor dem Start steht der Logger womöglich noch nicht, deshalb hier
            // bewusst auf stderr statt über `tracing`.
            eprintln!("Error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> anyhow::Result<()> {
    let path = match parse_args()? {
        Args::Print(text) => {
            print!("{text}");
            return Ok(());
        }
        Args::Check(config) => return check(&config),
        Args::PolicyTest {
            config,
            domain,
            client,
        } => return policy_test(&config, &domain, client.as_deref()),
        Args::Run(path) => path,
    };

    tracing_subscriber::fmt()
        .with_env_filter(alpendns::logging::diagnostics_filter(
            std::env::var("RUST_LOG").ok().as_deref(),
        ))
        .init();

    let config = Config::load(&path)?;
    // Vor dem Zerlegen der Konfiguration: der Blueprint liest quer über
    // Clients, Policies und Listennamen.
    let blueprint = Blueprint::from_config(&config)?;
    let client_count = config.client.len();
    let policy_count = config.policy.len();
    // Für die API zusammenstellen, solange die Konfiguration noch vollständig ist.
    let policy_infos: Vec<PolicyInfo> = config
        .policy
        .iter()
        .map(|entry| PolicyInfo {
            name: entry.name.clone(),
            blocklists: entry.blocklists.clone(),
            allowlists: entry.allowlists.clone(),
            regex: entry.regex.len(),
            schedules: entry.schedule.iter().map(|s| s.name.clone()).collect(),
            clients: config
                .client
                .iter()
                .filter(|client| client.policy == entry.name)
                .map(|client| client.name.clone())
                .collect(),
        })
        .collect();
    // Client-Name → Adresse, solange die Konfiguration noch vollständig ist.
    // Ausgewertet wird mit der ersten Adresse eines Clients — dieselbe Wahl wie
    // bei `alpendns policy test`, damit UI und Kommandozeile dasselbe sagen.
    let client_addrs: std::collections::HashMap<String, std::net::IpAddr> = config
        .client
        .iter()
        .filter_map(|entry| {
            let address = entry.matches.ip.first()?;
            let net = alpendns::config::parse_net(address).ok()?;
            Some((entry.name.clone(), net.addr()))
        })
        .collect();

    // Die Detektoren brauchen die forward_zone-Einträge (für den
    // Rebinding-Schutz) und damit die noch vollständige Konfiguration.
    let detectors = alpendns::detect::from_config(
        &config.detection,
        config.rebinding_allow_zones(),
        SystemClock,
        SystemWallClock,
    );
    let detector_settings = detectors.configured();

    let server_config = config.server;
    let cache_config = config.cache;
    let privacy_config = config.privacy;
    let privacy = privacy::Settings::from(&privacy_config);
    let api_config = config.api;
    let metrics_config = config.metrics;
    let block_page_config = config.block_page;
    let timeout = server_config.query_timeout;

    // Ein Pool; eine Auswahl pro Client wurde nicht umgesetzt.
    let pool_config = config
        .upstream_pool
        .into_iter()
        .next()
        .context("configuration without an upstream pool")?;
    let tls = Arc::new(Transport::default_tls_config()?);
    let upstream_names: Vec<String> = pool_config
        .resolver
        .iter()
        .map(|resolver| format!("{} ({})", resolver.name, resolver.addr.scheme()))
        .collect();
    // Mit ODoH geht jede Anfrage über den konfigurierten Proxy; die Validierung
    // hat schon sichergestellt, dass dann alle Resolver doh:// sprechen.
    let odoh_proxy = privacy_config
        .odoh
        .enabled
        .then(|| privacy_config.odoh.proxy.clone())
        .flatten();
    let upstreams: Vec<Upstream<Encrypted>> = pool_config
        .resolver
        .iter()
        .map(|resolver| -> anyhow::Result<Upstream<Encrypted>> {
            // Die Validierung stellt sicher, dass hier ein Name steht.
            let tls_name = resolver.tls_name.as_deref().unwrap_or_default();
            let backend = match (&odoh_proxy, &resolver.addr) {
                (Some(proxy), alpendns::config::UpstreamAddr::Doh { addr, path }) => {
                    Encrypted::Oblivious(OdohBackend::new(
                        OdohTransport::new(
                            proxy.clone(),
                            tls_name,
                            path,
                            *addr,
                            alpendns::upstream::odoh::well_known_config_url(tls_name),
                            timeout,
                            privacy,
                        )
                        .with_context(|| {
                            format!("ODoH transport for resolver '{}'", resolver.name)
                        })?,
                    ))
                }
                _ => Encrypted::Direct(Transport::new(
                    resolver.addr.clone(),
                    tls_name,
                    timeout,
                    privacy,
                    Arc::clone(&tls),
                )),
            };
            Ok(Upstream::new(
                resolver.name.clone(),
                // Der Transport heißt in Statistik und Metrik weiterhin `doh`;
                // ob er über einen Proxy geht, ist eine Eigenschaft der
                // Konfiguration und steht dort, nicht je Upstream.
                resolver.addr.scheme(),
                backend,
            ))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let strategy = pool_config.strategy;
    let seed_rotation = pool_config.seed_rotation;
    let zones: Vec<(hickory_proto::rr::Name, Failover<ForwardBackend>)> = config
        .forward_zone
        .iter()
        .map(|zone| {
            // Ein Backend je Server: jeder führt seinen eigenen Cookie- und
            // 0x20-Zustand. Gefragt wird in der Reihenfolge der Konfiguration.
            let backends = zone
                .upstream
                .servers()
                .iter()
                .map(|server| ForwardBackend::new(server.socket_addr(), timeout, privacy))
                .collect();
            (zone.zone.0.clone(), Failover::new(backends))
        })
        .collect();
    let zone_names: Vec<String> = config
        .forward_zone
        .iter()
        .map(|zone| zone.zone.0.to_string())
        .collect();
    // Nur die Namen: `LocalBackend` entscheidet, ob eine lokale Zone von einer
    // spezifischeren Weiterleitung überstimmt wird (ADR-0029); die
    // Weiterleitung selbst bleibt im ZoneRouter.
    let forward_names: Vec<hickory_proto::rr::Name> =
        zones.iter().map(|(name, _)| name.clone()).collect();
    // Dieselbe Information im Startlog, nicht nur in `check`: welche Zone
    // gewinnt, ist eine Eigenschaft der Konfiguration und soll beim Start
    // sichtbar sein (ADR-0029).
    let mut nested = std::collections::HashSet::new();
    for forward in &config.forward_zone {
        for local in &config.local_zone {
            if local.zone.0 != forward.zone.0
                && (local.zone.0.zone_of(&forward.zone.0) || forward.zone.0.zone_of(&local.zone.0))
                && nested.insert((local.zone.0.clone(), forward.zone.0.clone()))
            {
                tracing::info!(
                    local = %zone_label(&local.zone.0),
                    forward = %zone_label(&forward.zone.0),
                    "nested zones configured (ADR-0029); check shows the effective order"
                );
            }
        }
    }
    // `validate` hat die Tabellen schon gebaut, um Fehler beim Start zu melden;
    // hier entstehen sie noch einmal als das, was der Layer benutzt. Dieselbe
    // Funktion, damit `alpendns check` nicht auseinanderläuft mit dem Start.
    let local_zones = alpendns::local::build_zones(&config.local_zone)?;
    let local_labels: Vec<String> = local_zones
        .iter()
        .map(|zone| {
            format!(
                "{} ({} entries, fallback {})",
                zone.label(),
                zone.names().count(),
                zone.fallback().as_str()
            )
        })
        .collect();

    // Der Blueprint muss vor dem Zerlegen der Konfiguration gebaut werden.
    let blocking_config = config.blocking;
    let specs = alpendns::filter::source::specs_from_config(&config.blocklist, &config.allowlist);
    // Kürzestes Intervall aller Listen; Details in policy::run_updater.
    let refresh = config
        .blocklist
        .iter()
        .chain(config.allowlist.iter())
        .filter(|list| list.enabled)
        .map(|list| list.refresh)
        .min()
        .unwrap_or(Duration::from_secs(24 * 60 * 60));
    let loader = Loader::new(blocking_config.cache_dir.clone())?;
    let policy_source = Arc::new(PolicySource::new(
        blueprint,
        Lists::new(loader.clone(), specs),
    ));

    // Die Runtime wird von Hand gebaut statt über #[tokio::main]: ein Fehler
    // beim Start soll eine Fehlermeldung geben, kein Panic (CLAUDE.md B.1).
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("tokio runtime could not be started")?;

    runtime.block_on(async move {
        // Von außen nach innen: Cache → Zonen-Weiche → Pool bzw. LAN-Server.
        // Jede Schicht ist ein ResolveBackend, keine kennt die anderen.
        let pool = Arc::new(Pool::new(upstreams, strategy, SystemClock));
        let query_log = Arc::new(
            QueryLog::new(&privacy_config.logging)
                .context("query log could not be opened")?,
        );

        // Erststart ist strikt: lieber gar kein DNS als ungefiltertes DNS
        // (B.1 Regel 6). Spätere Ausfälle behandelt run_updater nachsichtig.
        // Blueprint und Listen aus demselben Stand — der Reload tauscht beide
        // zusammen ein.
        let policy_state = policy_source.state();
        let loaded = Arc::new(
            policy_state
                .lists()
                .load(true)
                .await
                .context("blocklists could not be loaded at startup")?,
        );
        let entries = loaded.total_entries();
        // Der Status liest den zuletzt geladenen Stand; der Erststart setzt ihn.
        policy_source.record_loaded(Arc::clone(&loaded));
        let engine = Arc::new(
            Engine::new(
                policy_state.blueprint().build(&loaded)?,
                entries,
                &blocking_config,
                SystemClock,
                SystemWallClock,
            )
            .with_detectors(detectors),
        );
        // `Blueprint::build` hat die Arc<Matcher> geklont. `loaded` würde die
        // Startgeneration sonst bis zum Prozessende festhalten — weil der
        // erste Tausch schon kurz nach dem Start passieren kann, wäre das
        // eine zweite volle Matcher-Generation im Speicher.
        drop(loaded);

        // Von außen nach innen: Filter → Cache → Lokale Zonen → Zonen-Weiche
        // → Pool. Gefiltert wird vor dem Cache, damit dieser die ungefilterte
        // Antwort hält und alle Clients sie teilen können (ARCHITECTURE.md §4);
        // eine lokale Zone steht vor der Weiche, weil ein Eintrag spezifischer
        // ist als eine Zone.
        let caching = CachingBackend::new(
            LocalBackend::new(
                local_zones,
                forward_names,
                ZoneRouter::new(zones, Arc::clone(&pool)),
            ),
            &cache_config,
            SystemClock,
        );
        // Handle auf den Cache behalten, bevor das Backend in den Server wandert:
        // beim Herunterfahren soll die Trefferquote im Log stehen. Die Werte
        // stehen auch über den Metrik-Endpunkt und `/api/status` bereit.
        let cache = Arc::clone(caching.cache());
        let backend = PolicyBackend::new(Arc::clone(&engine), caching);
        // Pflicht, bevor der Server irgendwo lauscht, wo er nicht nur sein
        // eigenes LAN sieht (CLAUDE.md B.5). Abschaltbar, aber per Default an.
        let limiter = RateLimiter::from_config(
            &server_config.rate_limit,
            Arc::new(SystemClock) as Arc<dyn alpendns::clock::Clock>,
        );
        // Die Zähler des TCP-Listeners gehören in die Metriken, also werden sie
        // hier angelegt und dem Server hereingereicht.
        let tcp_stats = Arc::new(TcpStats::default());
        let bound = Server::new(
            backend,
            server_config.edns.udp_payload_size,
            Arc::clone(&query_log),
        )
            .with_rate_limit(limiter.clone())
            .with_tcp_stats(Arc::clone(&tcp_stats))
            .bind(&server_config)
            .await
            .context("listeners could not be opened")?;

        tracing::info!(
            udp = ?bound.udp_addrs(),
            tcp = ?bound.tcp_addrs(),
            upstreams = ?upstream_names,
            strategy = ?strategy,
            seed_rotation = ?seed_rotation,
            forward_zones = ?zone_names,
            local_zones = ?local_labels,
            cache_entries = cache_config.max_entries,
            serve_stale = cache_config.serve_stale,
            list_entries = entries,
            clients = client_count,
            policies = policy_count,
            blocking = ?blocking_config.mode,
            logging = ?privacy_config.logging.mode,
            dnssec = privacy.dnssec,
            odoh = odoh_proxy.is_some(),
            detectors = ?detector_settings
                .iter()
                .map(|(detector, action)| format!("{}={}", detector.as_str(), action.as_str()))
                .collect::<Vec<_>>(),
            rate_limit = limiter.as_ref().map_or_else(
                || "off".to_owned(),
                |limiter| {
                    let (rate, burst) = limiter.limits();
                    format!("{rate:.0}/s, burst {burst:.0}")
                }
            ),
            "AlpenDNS started"
        );

        let shutdown = CancellationToken::new();

        // Das Query-Log puffert (Finding B3 in docs/TODOS.md); hier geht der
        // Puffer im Takt auf Platte. In jedem Modus außer `full` endet die
        // Aufgabe von selbst, weil es keine Datei gibt.
        tokio::spawn(alpendns::logging::run_flusher(
            Arc::clone(&query_log),
            shutdown.clone(),
        ));

        // Der Seed von split_by_zone wird regelmäßig neu gezogen, damit kein
        // Anbieter über die Zeit ein stabiles Bild lernt (FEATURES.md P2).
        tokio::spawn(alpendns::upstream::pool::run_seed_rotation(
            Arc::clone(&pool),
            seed_rotation,
            shutdown.clone(),
        ));
        tokio::spawn(report_stats(
            Arc::clone(&cache),
            Arc::clone(&pool),
            Arc::clone(&engine),
            shutdown.clone(),
        ));
        // API und Metriken sind zwei Listener, weil sie verschiedene Zielgruppen
        // haben: die API zeigt Namen und braucht einen Token, die Metriken
        // enthalten keine und werden von einem Scraper ohne Token abgeholt.
        let history = Arc::new(Mutex::new(History::new(std::time::Instant::now())));
        // Zuerst der konkrete Arc: dieselbe Instanz dient der API als
        // `StatusSource` und der Blockseite als `BlockPageSource`.
        let runtime = Arc::new(Runtime {
            cache: Arc::clone(&cache),
            pool: Arc::clone(&pool),
            engine: Arc::clone(&engine),
            log: Arc::clone(&query_log),
            source: Arc::clone(&policy_source),
            policies: policy_infos.clone(),
            blocking_mode: blocking_config.mode,
            seed_rotation,
            dnssec: privacy.dnssec,
            privacy,
            started: std::time::Instant::now(),
            history: Arc::clone(&history),
            client_addrs: client_addrs.clone(),
            limiter: limiter.clone(),
            tcp_stats: Arc::clone(&tcp_stats),
        });
        let source: Arc<dyn StatusSource> = runtime.clone();
        tokio::spawn(sample_history(
            Arc::clone(&source),
            history,
            shutdown.clone(),
        ));

        if api_config.enabled {
            let token = read_or_create_token(&api_config.token_file)?;
            let state = ApiState::new(
                Arc::clone(&source),
                Arc::clone(&query_log),
                Arc::from(token.as_str()),
            );
            let listener = tokio::net::TcpListener::bind(api_config.listen)
                .await
                .with_context(|| format!("API listener on {}", api_config.listen))?;
            tracing::info!(listen = %api_config.listen, token_file = %api_config.token_file.display(), "API and web UI");
            let router = alpendns::api::router(state);
            let signal = shutdown.clone();
            tokio::spawn(async move {
                let _ = axum::serve(listener, router)
                    .with_graceful_shutdown(async move { signal.cancelled().await })
                    .await;
            });
        }

        if metrics_config.enabled {
            let state = ApiState::new(
                Arc::clone(&source),
                Arc::clone(&query_log),
                Arc::from(""),
            );
            let listener = tokio::net::TcpListener::bind(metrics_config.listen)
                .await
                .with_context(|| format!("metrics listener on {}", metrics_config.listen))?;
            tracing::info!(listen = %metrics_config.listen, path = %metrics_config.path, "metrics");
            let router = alpendns::api::metrics_router(state, &metrics_config.path);
            let signal = shutdown.clone();
            tokio::spawn(async move {
                let _ = axum::serve(listener, router)
                    .with_graceful_shutdown(async move { signal.cancelled().await })
                    .await;
            });
        }

        // Die Erklärseite auf der Sinkhole-Adresse. Eigener Listener, weil sie
        // offen ist: die API zeigt Namen und verlangt dafür einen Token.
        if block_page_config.enabled {
            let listener = tokio::net::TcpListener::bind(block_page_config.listen)
                .await
                .with_context(|| format!("block page listener on {}", block_page_config.listen))?;
            // Kein Name, kein Kopf: der Host steht im Antwortkörper, nirgends
            // im Log (B.1 Regel 3).
            tracing::info!(listen = %block_page_config.listen, "block page (HTTP, no token)");
            let page_source: Arc<dyn BlockPageSource> = runtime.clone();
            let router = alpendns::api::block_page::router(page_source);
            let signal = shutdown.clone();
            tokio::spawn(async move {
                // Connect-Info ist nicht optional: der Handler liest die
                // Peer-Adresse für die Policy-Auswertung. Mit dem blanken
                // Router käme dort zur Laufzeit ein 500er.
                let service =
                    router.into_make_service_with_connect_info::<std::net::SocketAddr>();
                let _ = axum::serve(listener, service)
                    .with_graceful_shutdown(async move { signal.cancelled().await })
                    .await;
            });
        }

        // Der Notify weckt run_updater, sobald ein Reload einen neuen Stand
        // eingetauscht hat, damit er sofort lädt statt auf den nächsten
        // Refresh-Tick zu warten.
        let reload_wake = Arc::new(Notify::new());
        // Erst nach dem Binden der Listener-Sockets: der erste Abruf des
        // Updaters löst die Listen-URL über den Host auf, und der kann sich
        // selbst fragen. Die Sockets nehmen die Anfrage schon an, auch bevor
        // die Annahmeschleifen sie auslesen.
        tokio::spawn(alpendns::policy::run_updater(
            Arc::clone(&engine),
            Arc::clone(&policy_source),
            refresh,
            Arc::clone(&reload_wake),
            shutdown.clone(),
        ));

        // SIGHUP lädt die Konfiguration neu. Der Rest — Listener, TLS, Cache,
        // Drosselung, Block-Modus, Detektoren — wird beim Start fest eingebaut
        // und braucht einen Neustart; das sagt das Log bei jedem Reload.
        tokio::spawn(reload_on_hangup(
            path,
            Arc::clone(&policy_source),
            loader,
            Arc::clone(&reload_wake),
            shutdown.clone(),
        ));

        let signals = shutdown.clone();
        tokio::spawn(async move {
            wait_for_signal().await;
            tracing::info!("signal received, running queries are still being answered");
            signals.cancel();
        });

        bound.run(shutdown).await;
        // Von Hand, nicht durch die Flush-Aufgabe: die wird beim Herunterfahren
        // abgebrochen und nicht abgewartet, und was im Puffer steht, wäre mit
        // dem Prozess weg.
        query_log.flush();
        log_stats(&cache, &pool, &engine, "cache balance");
        tracing::info!("stopped");
        Ok(())
    })
}

/// Schreibt die Cache-Bilanz regelmäßig ins Log, solange sich etwas getan hat.
///
/// Nur Summen, keine Namen — das ist unabhängig vom Log-Modus zulässig
/// (CLAUDE.md B.1, Regel 3). Ohne Verkehr wird nichts geschrieben, damit ein
/// Server im Leerlauf still bleibt.
/// Zählt die geladenen Listen je Format, häufigstes zuerst.
///
/// Für die Metrik `alpendns_lists`: sie soll belegen, welche Formate im Betrieb
/// tatsächlich vorkommen — die Frage vor jeder weiteren Streichung.
fn count_formats(lists: &[ListInfo]) -> Vec<(String, u64)> {
    let mut counted: std::collections::HashMap<&str, u64> = std::collections::HashMap::new();
    for list in lists {
        *counted.entry(list.format.as_str()).or_default() += 1;
    }
    let mut counted: Vec<(String, u64)> = counted
        .into_iter()
        .map(|(format, count)| (format.to_owned(), count))
        .collect();
    counted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    counted
}

/// Das Alter jeder Liste, nach Namen.
///
/// Bei jeder Abfrage neu bestimmt und nicht beim Start einmal: die Listen werden
/// zur Laufzeit nachgeladen, und ein `SIGHUP` tauscht sie aus. Ein eingefrorenes
/// Datum würde nur die Laufzeit des Prozesses messen — eine Anzeige, die immer
/// "gerade geholt" sagt und genau das stille Scheitern verdeckt, das sie
/// aufdecken soll.
fn list_ages(source: &PolicySource) -> std::collections::HashMap<String, Age> {
    source.state().lists().ages().into_iter().collect()
}

/// Der Listenstand, den der Status zeigt.
///
/// Namen und Einträge kommen aus dem zuletzt **geladenen** Satz, nicht aus dem
/// vom Start und nicht aus der Konfiguration: angezeigt werden soll, was
/// tatsächlich gilt. Eine Liste, die beim letzten Update scheiterte, bleibt mit
/// ihrem alten Stand sichtbar. Das Alter kommt bei jeder Abfrage frisch von
/// Platte, damit die Anzeige mitaltert.
fn current_lists(source: &PolicySource) -> Vec<ListInfo> {
    let state = source.state();
    let Some(loaded) = source.loaded() else {
        return Vec::new();
    };
    let ages = list_ages(source);
    loaded
        .names()
        .map(|name| {
            with_age(
                &ListInfo {
                    name: name.to_string(),
                    entries: loaded.get(name).map_or(0, |matcher| matcher.len()),
                    source: state.lists().source_of(name).unwrap_or("?").to_owned(),
                    format: state
                        .lists()
                        .format_of(name)
                        .unwrap_or_else(|| "?".to_owned()),
                    fetched_at: None,
                    published_at: None,
                },
                &ages,
            )
        })
        .collect()
}

/// Ergänzt eine Liste um ihr Alter. Siehe [`list_ages`].
fn with_age(info: &ListInfo, ages: &std::collections::HashMap<String, Age>) -> ListInfo {
    let age = ages.get(&info.name);
    ListInfo {
        fetched_at: age.and_then(Age::fetched_rfc3339),
        published_at: age.and_then(|age| age.published_at.clone()),
        ..info.clone()
    }
}

async fn report_stats<C: alpendns::clock::Clock>(
    cache: Arc<alpendns::cache::Cache<C>>,
    pool: Arc<Pool<Encrypted, SystemClock>>,
    engine: Arc<PolicyEngine>,
    shutdown: CancellationToken,
) {
    let mut ticker = tokio::time::interval(STATS_INTERVAL);
    // Der erste Tick kommt sofort; den wollen wir nicht.
    ticker.tick().await;
    let mut last = cache.stats();
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = ticker.tick() => {}
        }
        let current = cache.stats();
        if current != last {
            log_stats(&cache, &pool, &engine, "Cache");
            last = current;
        }
    }
}

fn log_stats<C: alpendns::clock::Clock>(
    cache: &alpendns::cache::Cache<C>,
    pool: &Pool<Encrypted, SystemClock>,
    engine: &PolicyEngine,
    message: &'static str,
) {
    let stats = cache.stats();
    tracing::info!(
        hits = stats.hits,
        stale_hits = stats.stale_hits,
        misses = stats.misses,
        entries = cache.len(),
        hit_rate = format!("{:.1} %", stats.hit_rate() * 100.0),
        "{message}"
    );
    let filtered = engine.stats();
    tracing::info!(
        blocked = filtered.blocked,
        allowed = filtered.allowed,
        passed = filtered.passed,
        entries = filtered.entries,
        "Policy"
    );
    for upstream in pool.stats() {
        tracing::info!(
            upstream = %upstream.name,
            ok = upstream.successes,
            failed = upstream.failures,
            rtt = ?upstream.rtt,
            down = upstream.down,
            "Upstream"
        );
    }
}

/// Kurzform für den Engine-Typ, wie ihn das Binary benutzt.
type PolicyEngine = Engine<SystemClock, SystemWallClock>;

/// Was die API vom laufenden Server sieht.
///
/// Bündelt die konkreten Typen, damit das API-Modul nicht über Cache-, Uhr- und
/// Backend-Typ generisch sein muss.
struct Runtime {
    cache: Arc<alpendns::cache::Cache<SystemClock>>,
    pool: Arc<Pool<Encrypted, SystemClock>>,
    engine: Arc<PolicyEngine>,
    log: Arc<QueryLog>,
    /// Die Listenquellen in ihrem *aktuellen* Stand — nicht der Stand vom Start.
    ///
    /// Ein `SIGHUP` tauscht sie aus, und das Alter einer Liste hängt an der
    /// Quelle, aus der sie kommt. Über den `PolicySource` zu gehen heißt: die
    /// Altersangabe folgt einem Reload. Welche Listen aufgeführt werden und mit
    /// wie vielen Einträgen, entscheidet der zuletzt geladene Stand
    /// (`PolicySource::loaded`), also das, was tatsächlich gilt.
    source: Arc<PolicySource>,
    policies: Vec<PolicyInfo>,
    blocking_mode: alpendns::filter::block::BlockMode,
    /// Abstand der Seed-Rotation aus der Konfiguration.
    seed_rotation: Duration,
    /// Ob die Signaturkette selbst nachgerechnet wird.
    dnssec: bool,
    /// Was in `[privacy]` eingestellt ist, für die Anzeige an/aus.
    privacy: privacy::Settings,
    started: std::time::Instant,
    /// Die Zeitreihe der letzten 24 Stunden. Hinter einem Mutex, aber außerhalb
    /// des Anfragepfads: hier schreibt nur der Sampler alle 30 Sekunden.
    history: Arc<Mutex<History>>,
    /// Client-Name → erste konfigurierte Adresse, für `/api/explain`.
    /// Dieselbe Auswahl wie bei `alpendns policy test`.
    client_addrs: std::collections::HashMap<String, std::net::IpAddr>,
    /// Fehlt, wenn die Drosselung abgeschaltet ist.
    limiter: Option<Arc<RateLimiter>>,
    /// Die Zähler des TCP-Listeners, der sie selbst hochzählt.
    tcp_stats: Arc<TcpStats>,
}

impl StatusSource for Runtime {
    fn snapshot(&self) -> alpendns::metrics::Snapshot {
        alpendns::metrics::Snapshot {
            log: self.log.stats(),
            latency: self.log.latency(),
            cache: self.cache.stats(),
            cache_entries: self.cache.len(),
            policy: self.engine.stats(),
            upstreams: self.pool.stats(),
            uptime: self.started.elapsed(),
            blocking_mode: self.blocking_mode,
            logging_mode: self.log.mode(),
            list_formats: count_formats(&self.lists()),
            list_ages: list_ages(&self.source)
                .into_iter()
                .filter_map(|(name, age)| {
                    Some((name, age.seconds_since_fetch(std::time::SystemTime::now())?))
                })
                .collect(),
            privacy: alpendns::privacy::counters(),
            privacy_settings: self.privacy,
            aggregate_k: self.log.aggregate_k(),
            zone_seed_rotation: self.seed_rotation,
            zone_seed_rotations: self.pool.rotations(),
            dnssec_enabled: self.dnssec,
            dnssec: alpendns::dnssec::counters(),
            detectors: self.engine.detectors(),
            detections: alpendns::detect::counters(),
            below_threshold_queries: self.log.top(0).below_threshold_queries,
            rate_limit: self.limiter.as_ref().map(|limiter| {
                let (rate, burst) = limiter.limits();
                alpendns::metrics::RateLimitStats {
                    per_client_qps: rate,
                    burst,
                    throttled: limiter.throttled(),
                    tracked: limiter.tracked(),
                }
            }),
            tcp: self.tcp_stats.counters(),
        }
    }

    fn lists(&self) -> Vec<ListInfo> {
        current_lists(&self.source)
    }

    fn policies(&self) -> Vec<PolicyInfo> {
        self.policies.clone()
    }

    fn grant(&self, domain: &str, ttl: Duration) {
        self.engine.temporary().grant(domain, ttl);
    }

    fn revoke(&self, domain: &str) {
        self.engine.temporary().revoke(domain);
    }

    fn deny(&self, domain: &str, ttl: Duration) {
        self.engine.denied().grant(domain, ttl);
    }

    fn undeny(&self, domain: &str) {
        self.engine.denied().revoke(domain);
    }

    fn denials(&self) -> Vec<(String, Duration)> {
        self.engine.denied().active()
    }

    fn grants(&self) -> Vec<(String, Duration)> {
        self.engine.temporary().active()
    }

    fn history(&self) -> HistoryView {
        let history = self.history.lock().unwrap_or_else(PoisonError::into_inner);
        HistoryView {
            bucket_seconds: history.bucket_seconds(),
            upstreams: history.upstreams().to_vec(),
            buckets: history.buckets(),
        }
    }

    fn explain(&self, domain: &str, client: Option<&str>) -> Result<Explanation, String> {
        let peer = match client {
            None => std::net::IpAddr::from([127, 0, 0, 1]),
            Some(name) => *self
                .client_addrs
                .get(name)
                .ok_or_else(|| format!("no client named '{name}'"))?,
        };
        alpendns::policy::explain(&self.engine, domain, peer)
    }
}

impl BlockPageSource for Runtime {
    /// Der Grund für die Blockseite, ohne Zähler und ohne Detektoren.
    ///
    /// Ein Parse-Fehler ist kein Block: der Handler hat den Namen aus dem
    /// `Host`-Kopf bereits geprüft, und wenn hier doch etwas scheitert, ist der
    /// neutrale Text die sichere Antwort.
    fn cause(&self, name: &str, peer: std::net::IpAddr) -> alpendns::policy::BlockCause {
        alpendns::policy::block_cause(&self.engine, name, peer)
            .unwrap_or(alpendns::policy::BlockCause::NotBlocked)
    }
}

/// Schreibt alle 30 Sekunden den Zählerstand in die Zeitreihe.
///
/// Gemessen wird der Snapshot, nicht die einzelne Anfrage: die Zeitreihe kann
/// dadurch gar keinen Namen sehen, auch nicht versehentlich. 30 Sekunden sind
/// zehnmal feiner als ein Eimer — genug, dass ein Neustart des Samplers oder
/// ein verpasster Tick die Kurve nicht sichtbar verbiegt.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(30);

async fn sample_history(
    source: Arc<dyn StatusSource>,
    history: Arc<Mutex<History>>,
    shutdown: CancellationToken,
) {
    let mut ticker = tokio::time::interval(SAMPLE_INTERVAL);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = ticker.tick() => {}
        }
        let snapshot = source.snapshot();
        let names: Vec<String> = snapshot
            .upstreams
            .iter()
            .map(|upstream| upstream.name.clone())
            .collect();
        let sample = Sample {
            queries: snapshot.log.queries,
            blocked: snapshot.log.blocked,
            cache_hits: snapshot
                .cache
                .hits
                .saturating_add(snapshot.cache.stale_hits),
            cache_misses: snapshot.cache.misses,
            upstreams: snapshot
                .upstreams
                .iter()
                .map(|upstream| upstream.successes)
                .collect(),
        };
        history
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .observe(sample, &names, std::time::Instant::now());
    }
}

/// Liest den API-Token oder legt einen an.
///
/// Ohne diesen Schritt müsste vor dem ersten Start jemand von Hand eine Datei
/// mit Zufallszeichen anlegen, nur um die UI überhaupt zu sehen. Die Datei
/// bekommt Rechte 0600 — sie ist das Passwort.
///
/// Neu angelegt wird sie gleich mit 0600, nicht erst geschrieben und danach
/// ge-`chmod`et: dazwischen wäre das frische Passwort für alle lesbar.
fn read_or_create_token(path: &std::path::Path) -> anyhow::Result<String> {
    if let Ok(existing) = std::fs::read_to_string(path) {
        // Vor dem Leerprüfen: eine leere Datei wird unten neu beschrieben, und
        // `mode(0o600)` wirkt nur beim Anlegen, nicht auf eine vorhandene.
        #[cfg(unix)]
        tighten_permissions(path)?;
        let trimmed = existing.trim().to_owned();
        if !trimmed.is_empty() {
            return Ok(trimmed);
        }
    }

    let token: String = (0..32)
        .map(|_| {
            let byte: u8 = rand::random_range(0..16);
            char::from_digit(u32::from(byte), 16).unwrap_or('0')
        })
        .collect();

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating the directory for {}", path.display()))?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options
        .open(path)
        .and_then(|mut file| std::io::Write::write_all(&mut file, format!("{token}\n").as_bytes()))
        .with_context(|| format!("writing the token to {}", path.display()))?;
    tracing::info!(path = %path.display(), "created a new API token");
    Ok(token)
}

/// Nimmt Gruppe und Rest die Rechte an der Token-Datei, falls sie welche haben.
/// Strengere Rechte als 0600 bleiben, wie sie sind.
#[cfg(unix)]
fn tighten_permissions(path: &std::path::Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = std::fs::metadata(path)
        .with_context(|| format!("reading the permissions of {}", path.display()))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("setting the permissions on {}", path.display()))?;
        tracing::warn!(
            path = %path.display(),
            was = format!("{:o}", mode & 0o777),
            "the API token file was readable by others; permissions set to 600"
        );
    }
    Ok(())
}

/// Zonenname für die Ausgabe: ohne den Punkt am Ende, den nur der Draht braucht.
fn zone_label(name: &hickory_proto::rr::Name) -> String {
    if name.is_root() {
        ".".to_owned()
    } else {
        name.to_ascii().trim_end_matches('.').to_owned()
    }
}

/// `alpendns check`
///
/// Läuft als `ExecStartPre` vor jedem Start (ROADMAP Phase 9, Schritt 3). Der
/// Sinn ist nicht die Ausgabe, sondern der Exit-Code: schlägt die Prüfung fehl,
/// startet systemd den neuen Prozess gar nicht erst — und die alte Instanz
/// läuft weiter, statt beim Neustart über eine kaputte Datei zu stolpern.
///
/// Geprüft wird ausdrücklich **nichts, was Netz braucht**: kein Listen-Download,
/// keine Upstream-Verbindung. Ein Startskript, das auf das Internet wartet, ist
/// ein Startskript, das irgendwann hängt.
/// Die Zusammenfassung, die `check` über die Erreichbarkeit druckt.
///
/// Die DNS-Listener sind das eine; der Block-Port ist keine offene Rekursion,
/// aber unauthentifiziert. Steht er auf einer nicht nur lokalen Adresse, darf
/// die Zeile nicht "nur aus dem eigenen Netz" behaupten — der Operator liest
/// die Zusammenfassung, nicht unbedingt die Zeile darunter.
fn reachability_verdict(config: &Config) -> &'static str {
    if !config.public_listeners().is_empty() {
        "\nOK — with one note:"
    } else if config.block_page_is_exposed() {
        "\nOK — DNS reachable only from your own network; the block page is not."
    } else {
        "\nOK — reachable only from your own network."
    }
}

fn check(path: &std::path::Path) -> anyhow::Result<()> {
    let config = Config::load(path)?;
    // Der Blueprint liest quer über Clients, Policies und Listennamen; ohne ihn
    // fiele ein Verweis auf eine unbekannte Liste erst beim Start auf.
    Blueprint::from_config(&config)?;

    println!("Configuration: {}", path.display());
    println!(
        "  Listeners:   UDP {:?}, TCP {:?}",
        config.server.listen_udp, config.server.listen_tcp
    );
    println!(
        "  Upstreams:   {}",
        config
            .upstream_pool
            .iter()
            .flat_map(|pool| pool.resolver.iter())
            .map(|resolver| format!("{} ({})", resolver.name, resolver.addr.scheme()))
            .collect::<Vec<_>>()
            .join(", ")
    );
    println!(
        "  Lists:       {} blocklists, {} allowlists",
        config.blocklist.iter().filter(|list| list.enabled).count(),
        config.allowlist.iter().filter(|list| list.enabled).count()
    );
    println!(
        "  Policies:    {} for {} clients",
        config.policy.len(),
        config.client.len()
    );
    println!(
        "  Blocking:    {:?}, Logging: {:?}",
        config.blocking.mode, config.privacy.logging.mode
    );
    let ddr = hickory_proto::rr::Name::from_ascii("resolver.arpa.").ok();
    for zone in &config.local_zone {
        // `validate` ist bereits durchgelaufen; der Fehlerfall steht hier nur,
        // damit diese Zeile nicht selbst scheitern kann.
        let Ok(built) = alpendns::local::build_zone(zone) else {
            continue;
        };
        println!(
            "  Local:       {} — {} entries, fallback {}",
            built.label(),
            built.names().count(),
            built.fallback().as_str()
        );
        // Kein Fehler, sondern der Zustand, den man leicht überliest: der
        // Default ist Split-Horizon, also geht alles Unbenannte weiter hinaus.
        // Wer "miloo.at komplett ausschließen" gemeint hat, sieht es hier.
        if !built.is_closed() {
            // Liegt die offene Zone in einer weniger spezifischen
            // Weiterleitung, gehen die unbenannten Namen dorthin — nicht in
            // den Pool. Die Zeile darunter nennt die Weiterleitung.
            let in_forward = config.forward_zone.iter().any(|forward| {
                forward.zone.0.zone_of(built.zone())
                    && forward.zone.0 != *built.zone()
                    && !ddr.as_ref().is_some_and(|ddr| ddr.zone_of(&forward.zone.0))
            });
            if in_forward {
                println!(
                    "               Names without an entry follow normal resolution (see the forward \
                     zone below)."
                );
            } else {
                println!("               Names without an entry go on to the upstream.");
            }
            println!("               To exclude the zone completely: fallback = \"nxdomain\".");
        }
    }
    let mut seen = std::collections::HashSet::new();
    for zone in &config.forward_zone {
        if !seen.insert(zone.zone.0.clone()) {
            println!(
                "               duplicate forward_zone {} — only the first entry is used.",
                zone_label(&zone.zone.0)
            );
        }
        let dead = ddr.as_ref().is_some_and(|ddr| ddr.zone_of(&zone.zone.0));
        let servers = zone
            .upstream
            .servers()
            .iter()
            .map(|server| format!("{}://{}", server.scheme(), server.socket_addr()))
            .collect::<Vec<_>>()
            .join(", ");
        println!(
            "  Forward:     {} → {}{}",
            zone_label(&zone.zone.0),
            servers,
            if dead {
                " (not asked: resolver.arpa is answered locally)"
            } else {
                ""
            }
        );
    }
    // Verschachtelte Zonen sind seit ADR-0029 erlaubt. Die Zeilen nennen die
    // Richtung, nicht einen pauschalen Sieger: eine offene lokale Zone
    // beantwortet nur ihre Einträge und reicht den Rest weiter.
    for forward in &config.forward_zone {
        // A forward zone below resolver.arpa is never asked (DDR answers
        // first); no pair line should advertise it as live.
        let dead = ddr.as_ref().is_some_and(|ddr| ddr.zone_of(&forward.zone.0));
        if dead {
            continue;
        }
        for local in &config.local_zone {
            if local.zone.0 == forward.zone.0 {
                continue;
            }
            if local.zone.0.zone_of(&forward.zone.0) {
                println!(
                    "               {} (forward) lies inside local zone {}: the forward zone wins for \
                     that name and everything below it, except names a more specific zone answers \
                     itself.",
                    zone_label(&forward.zone.0),
                    zone_label(&local.zone.0)
                );
            } else if forward.zone.0.zone_of(&local.zone.0) {
                println!(
                    "               local zone {} lies inside forward zone {}: its entries are \
                     answered locally, except under a more specific forward zone; {}",
                    zone_label(&local.zone.0),
                    zone_label(&forward.zone.0),
                    if local.fallback == alpendns::local::Fallback::Nxdomain {
                        "everything else is NXDOMAIN, unless a more specific zone answers it."
                    } else {
                        "the rest goes on to normal resolution; a more specific zone still wins."
                    }
                );
            }
        }
    }
    let limit = &config.server.rate_limit;
    if limit.enabled {
        println!(
            "  Rate limit:  {} queries/s per client, burst {}",
            limit.per_client_qps, limit.burst
        );
    } else {
        println!("  Rate limit:  off");
    }
    // Die Detektoren stehen in der Konfiguration wie eine Ein/Aus-Angabe und
    // sind in Wahrheit mehr: zwei von ihnen können eingeschaltet sein und
    // trotzdem nichts finden. Nach einer Woche Beobachtung sähe das aus wie
    // "keine Fehlalarme". Wo das der Fall ist, steht es hier.
    println!("  Detectors:   {}", config.detection.check_line());

    // Verzeichnisse: die häufigste Ursache für einen Start, der an der
    // Konfiguration nicht scheitert und trotzdem nicht funktioniert. Nach einem
    // Upgrade gehört ein Verzeichnis schnell wieder root statt dem Dienstuser.
    let mut problems: Vec<String> = Vec::new();
    writable(
        &config.blocking.cache_dir,
        "blocking.cache_dir",
        &mut problems,
    );
    if config.api.enabled
        && let Some(parent) = config.api.token_file.parent()
    {
        writable(parent, "directory of api.token_file", &mut problems);
    }
    // Nur im Modus `full` wird überhaupt eine Datei geschrieben.
    if config.privacy.logging.mode == alpendns::logging::Mode::Full
        && let Some(parent) = config.privacy.logging.path.parent()
    {
        writable(parent, "directory of privacy.logging.path", &mut problems);
    }
    if !problems.is_empty() {
        anyhow::bail!("{}", problems.join("\n"));
    }

    // Der Hinweis zur Rotation steht vor dem OK und nicht darunter: die
    // Aufbewahrungsdauer der Namen ist die eine Entscheidung, die dieses System
    // nicht selbst trifft, und ein Query-Log ohne Rotation trifft sie
    // stillschweigend. Er ist trotzdem kein Fehler — der Exit-Code bleibt 0.
    if let Some(hint) = alpendns::logging::rotation_hint(
        config.privacy.logging.mode,
        &config.privacy.logging.path,
        std::path::Path::new(LOGROTATE_DIR),
    ) {
        println!("\nNote: {hint}");
    }

    // Derselbe Ton, derselbe Grund: kein Fehler, aber der eine Zustand, in dem
    // der Server läuft und trotzdem nichts beantwortet. Siehe `clock::time_sync_hint`.
    if let Some(hint) = alpendns::clock::time_sync_hint(
        config.privacy.dnssec,
        std::path::Path::new(TIME_SYNC_MARKER),
    ) {
        println!("\nNote: {hint}");
    }

    // Kein Fehler, sondern ein Hinweis: wer bewusst öffentlich lauscht, hat
    // sich dafür entschieden. Ungefragt darf das nur nicht passieren
    // (ROADMAP Phase 9, Schritt 6).
    let public = config.public_listeners();
    println!("{}", reachability_verdict(&config));
    if !public.is_empty() {
        for addr in &public {
            println!(
                "  {addr} is not restricted to a private address. If this port is \n\
                 reachable from the internet, the server is an open resolver."
            );
        }
        if !config.server.rate_limit.enabled {
            println!(
                "  On top of that server.rate_limit.enabled is false. An open resolver \n\
                 without rate limiting is an amplification reflector (CLAUDE.md B.5)."
            );
        }
    }
    // Eigene Zeile und nicht in `public_listeners`: dessen Text spricht vom
    // offenen Resolver, und eine HTTP-Seite ist keiner. Trotzdem soll niemand
    // übersehen, dass hier ein unauthentifizierter Port aufgeht.
    if config.block_page.enabled {
        println!(
            "  Block page:  http://{} — HTTP, no token; it shows the blocked name and the \
             matched list.",
            config.block_page.listen
        );
    }
    Ok(())
}

/// Prüft, ob in dieses Verzeichnis geschrieben werden kann.
///
/// Geprüft wird durch Hinschreiben, nicht durch Rechte-Rechnen: die effektiven
/// Rechte hängen an User, Gruppen, ACLs und den systemd-Direktiven zusammen,
/// und die einzige Antwort, auf die es ankommt, ist die des Kernels.
fn writable(dir: &std::path::Path, label: &str, problems: &mut Vec<String>) {
    if !dir.is_dir() {
        problems.push(format!(
            "{label}: {} does not exist (or is not a directory)",
            dir.display()
        ));
        return;
    }
    let probe = dir.join(".alpendns-check");
    match std::fs::write(&probe, b"") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
        }
        Err(error) => problems.push(format!(
            "{label}: cannot write in {} ({error})",
            dir.display()
        )),
    }
}

/// `alpendns policy test <domain> [--client <name>]`
///
/// Beantwortet die Frage "warum wurde das geblockt?" ohne Blick ins Log — und
/// ohne dass der Server laufen muss.
fn policy_test(path: &std::path::Path, domain: &str, client: Option<&str>) -> anyhow::Result<()> {
    let config = Config::load(path)?;
    let blueprint = Blueprint::from_config(&config)?;

    // Der Client wird über seinen Namen gesucht; ausgewertet wird dann mit
    // seiner ersten konfigurierten Adresse — denn danach wird auch im Betrieb
    // entschieden.
    let peer = match client {
        None => std::net::IpAddr::from([127, 0, 0, 1]),
        Some(name) => {
            let entry = config
                .client
                .iter()
                .find(|entry| entry.name == name)
                .with_context(|| {
                    let known: Vec<&str> = config.client.iter().map(|c| c.name.as_str()).collect();
                    format!(
                        "no client named '{name}'; configured are: {}",
                        if known.is_empty() {
                            "none".to_owned()
                        } else {
                            known.join(", ")
                        }
                    )
                })?;
            let address = entry
                .matches
                .ip
                .first()
                .context("this client has no address")?;
            alpendns::config::parse_net(address)
                .map_err(anyhow::Error::msg)?
                .addr()
        }
    };

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("tokio runtime could not be started")?;
    let loaded = runtime.block_on(async {
        let lists = Lists::new(
            Loader::new(config.blocking.cache_dir.clone())?,
            alpendns::filter::source::specs_from_config(&config.blocklist, &config.allowlist),
        );
        // Nachsichtig: die Simulation soll auch ohne Netz etwas sagen können,
        // dann eben auf Basis der zwischengespeicherten Listen.
        lists.load(false).await
    })?;

    let entries = loaded.total_entries();
    let engine = Engine::new(
        blueprint.build(&loaded)?,
        entries,
        &config.blocking,
        SystemClock,
        SystemWallClock,
    );

    // Dieselbe Auswertung, die `/api/explain` benutzt — sonst könnten
    // Kommandozeile und UI verschiedene Antworten auf dieselbe Frage geben.
    let explanation =
        alpendns::policy::explain(&engine, domain, peer).map_err(anyhow::Error::msg)?;

    println!("Domain:   {domain}");
    println!("Client:   {} ({peer})", client.unwrap_or("(default)"));
    println!(
        "Verdict:  {}",
        if explanation.blocked {
            "BLOCKED"
        } else {
            "allowed"
        }
    );
    println!("\nReasoning:");
    for (index, step) in explanation.steps.iter().enumerate() {
        println!("  {}. {step}", index.saturating_add(1));
    }
    Ok(())
}

/// Wartet auf SIGINT oder SIGTERM.
async fn wait_for_signal() {
    use tokio::signal::unix::{SignalKind, signal};

    let mut terminate = match signal(SignalKind::terminate()) {
        Ok(stream) => stream,
        Err(error) => {
            tracing::warn!(%error, "SIGTERM cannot be subscribed to, only SIGINT counts");
            let _ = tokio::signal::ctrl_c().await;
            return;
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
}

/// Lädt auf `SIGHUP` die Konfiguration neu und tauscht die Policy-Schicht.
///
/// Schlägt das Laden oder Bauen fehl, bleibt die alte Konfiguration aktiv —
/// ein Reload darf nie dazu führen, dass gefiltert werden sollte, aber nicht
/// gefiltert wird (ARCHITECTURE.md §7). Was nicht hot-reloadbar ist (Listener,
/// TLS, Cache, Drosselung, Block-Modus, Detektoren), nennt das Log ausdrücklich.
async fn reload_on_hangup(
    path: PathBuf,
    policy_source: Arc<PolicySource>,
    loader: Loader,
    wake: Arc<Notify>,
    shutdown: CancellationToken,
) {
    use tokio::signal::unix::{SignalKind, signal};

    let mut hangup = match signal(SignalKind::hangup()) {
        Ok(stream) => stream,
        Err(error) => {
            tracing::warn!(%error, "SIGHUP cannot be subscribed to, reload is unavailable");
            return;
        }
    };

    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = hangup.recv() => {}
        }
        match Config::load(&path) {
            Err(error) => tracing::error!(
                %error,
                "reload rejected, the old configuration stays active"
            ),
            Ok(config) => match policy_source.reload(&config, &loader) {
                Ok(()) => {
                    tracing::info!(
                        clients = config.client.len(),
                        policies = config.policy.len(),
                        "configuration reloaded; listeners, TLS, cache, rate limiting, local zones and block mode require a restart"
                    );
                    wake.notify_one();
                }
                Err(error) => tracing::error!(
                    %error,
                    "reload rejected, the old configuration stays active"
                ),
            },
        }
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("alpendns-token-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("Verzeichnis anlegen");
        dir
    }

    fn mode(path: &std::path::Path) -> u32 {
        std::fs::metadata(path)
            .expect("Metadaten")
            .permissions()
            .mode()
            & 0o777
    }

    #[test]
    fn a_new_token_file_is_only_readable_by_the_owner() {
        let dir = scratch("new");
        let path = dir.join("api.token");

        let token = read_or_create_token(&path).expect("Token anlegen");
        assert_eq!(mode(&path), 0o600);
        assert_eq!(token.len(), 32);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// SECURITY-AUDIT.md, "Low — API token file briefly with default
    /// permissions": eine vorhandene Datei mit zu offenen Rechten wurde nur
    /// gelesen und blieb so offen, wie sie war.
    #[test]
    fn an_existing_token_file_with_loose_permissions_is_tightened() {
        let dir = scratch("loose");
        let path = dir.join("api.token");
        std::fs::write(&path, "0123456789abcdef0123456789abcdef\n").expect("Datei schreiben");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .expect("Rechte setzen");

        let token = read_or_create_token(&path).expect("Token lesen");
        assert_eq!(token, "0123456789abcdef0123456789abcdef");
        assert_eq!(mode(&path), 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Eine leere Datei wird neu beschrieben. `mode(0o600)` beim Öffnen wirkt
    /// nur, wenn die Datei *angelegt* wird — eine vorhandene behielte ihre
    /// offenen Rechte samt dem frischen Token darin.
    #[test]
    fn an_empty_token_file_with_loose_permissions_gets_a_token_and_tight_permissions() {
        let dir = scratch("empty");
        let path = dir.join("api.token");
        std::fs::write(&path, "").expect("Datei schreiben");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .expect("Rechte setzen");

        let token = read_or_create_token(&path).expect("Token anlegen");
        assert_eq!(token.len(), 32);
        assert_eq!(mode(&path), 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Strengere Rechte als 0600 sind keine zu offenen und bleiben, wie sie sind.
    #[test]
    fn a_stricter_token_file_is_left_alone() {
        let dir = scratch("strict");
        let path = dir.join("api.token");
        std::fs::write(&path, "0123456789abcdef0123456789abcdef\n").expect("Datei schreiben");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400))
            .expect("Rechte setzen");

        read_or_create_token(&path).expect("Token lesen");
        assert_eq!(mode(&path), 0o400);
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Ein `Config` nur für die Frage, welche Zusammenfassung `check` druckt.
    /// `validate` bleibt außen vor: hier zählt allein, was im Feld steht.
    fn config_with(listen_udp: &str, block_page: Option<&str>) -> Config {
        let block = match block_page {
            Some(listen) => format!("[block_page]\nenabled = true\nlisten = \"{listen}\"\n"),
            None => String::new(),
        };
        toml::from_str(&format!(
            "[server]\nlisten_udp = [\"{listen_udp}\"]\n{block}"
        ))
        .expect("Testkonfiguration parst")
    }

    /// `public_listeners` lässt die Blockseite bewusst aus, damit deren Text
    /// nicht vom offenen Resolver spricht. Für die Zusammenfassung zählt aber,
    /// dass der unauthentifizierte Port offen ist: "nur aus dem eigenen Netz
    /// erreichbar" wäre für diesen Aufbau schlicht falsch.
    #[test]
    fn check_does_not_call_an_open_block_page_private() {
        let config = config_with("127.0.0.1:5353", Some("0.0.0.0:80"));
        let verdict = reachability_verdict(&config);
        assert!(verdict.contains("block page is not"), "{verdict}");
        assert!(
            !verdict.contains("reachable only from your own network."),
            "{verdict}"
        );
    }

    #[test]
    fn check_keeps_the_plain_line_when_the_block_page_is_local() {
        let config = config_with("127.0.0.1:5353", Some("127.0.0.1:80"));
        assert_eq!(
            reachability_verdict(&config),
            "\nOK — reachable only from your own network."
        );
    }

    #[test]
    fn check_keeps_the_plain_line_without_a_block_page() {
        let config = config_with("127.0.0.1:5353", None);
        assert_eq!(
            reachability_verdict(&config),
            "\nOK — reachable only from your own network."
        );
    }
}
