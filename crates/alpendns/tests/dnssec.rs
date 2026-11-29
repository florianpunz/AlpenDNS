//! DNSSEC: die Testvektoren aus Phase 7, Schritt 3.
//!
//! Drei Fälle, jeweils mit **echten** Signaturen und echter Kryptografie, nicht
//! mit von Hand gesetzten Urteilen:
//!
//! | Vektor | erwartet |
//! |---|---|
//! | gültige Signatur | `Secure`, Antwort geht durch, AD-Bit gesetzt |
//! | ungültige Signatur | `Bogus`, Antwort wird verworfen |
//! | fehlende Signatur in einer signierten Zone | `Bogus`, Antwort wird verworfen |
//!
//! **Aufbau.** Ein gefälschter Upstream (`Zone`) spielt eine kleine signierte
//! Zone: `example.test.` mit einem A-Record und dem DNSKEY der Zone. Der
//! öffentliche Schlüssel wird als Trust Anchor eingehängt, statt eine Kette bis
//! zur echten Root zu bauen — `DnssecDnsHandle` hört bei einem Schlüssel aus
//! dem Anchor-Store auf, nach DS-Records zu suchen. Damit bleibt der Test
//! klein, ohne dass an der Rechnerei etwas abgekürzt wird: dieselbe
//! Signaturprüfung läuft, die im Betrieb läuft.
//!
//! **Was hier nicht geprüft wird:** dass `Transport` den validierenden Griff
//! tatsächlich vorschaltet. Das steht in `encrypted.rs`
//! (`dnssec_sets_the_do_bit_on_the_wire`), weil es einen echten Transport
//! braucht.

#![allow(clippy::expect_used, clippy::indexing_slicing, clippy::panic)]

use std::sync::Arc;
use std::time::Duration;

use alpendns::dnssec::{self, Verdict};
use futures_util::StreamExt as _;
use hickory_net::DnsHandle;
use hickory_net::dnssec::DnssecDnsHandle;
use hickory_net::runtime::TokioRuntimeProvider;
use hickory_proto::dnssec::crypto::Ed25519SigningKey;
use hickory_proto::dnssec::rdata::DNSSECRData;
use hickory_proto::dnssec::rdata::NSEC;
use hickory_proto::dnssec::rdata::NSEC3;
use hickory_proto::dnssec::rdata::{DNSKEY, RRSIG};
use hickory_proto::dnssec::{DnssecSigner, Nsec3HashAlgorithm, SigningKey as _, TrustAnchors};
use hickory_proto::op::{DnsRequest, DnsResponse, Message, OpCode, ResponseCode};
use hickory_proto::rr::rdata::{A, CNAME, SOA};
use hickory_proto::rr::{DNSClass, Name, RData, Record, RecordSet, RecordType};

const ZONE: &str = "example.test.";
const HOST: &str = "www.example.test.";
const ALIAS: &str = "alias.example.test.";
const WILD_ALIAS: &str = "wild.example.test.";
const WILD_TARGET: &str = "probe.deep.example.test.";
const WILD_OWNER: &str = "*.deep.example.test.";

fn name(text: &str) -> Name {
    Name::from_ascii(text).expect("gültiger Name")
}

/// Wie eine Antwort von der Wahrheit abweicht.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Damage {
    /// Alles korrekt signiert.
    None,
    /// Die Signatur über dem A-Record ist verfälscht.
    BrokenSignature,
    /// Der A-Record kommt ohne Signatur, obwohl die Zone signiert ist.
    MissingSignature,
    BrokenCname,
    BrokenProof,
}

/// Eine kleine signierte Zone, die auf Anfragen antwortet.
///
/// Ein echter Signierer mit echtem Schlüssel — die Vektoren sollen an der
/// Kryptografie scheitern oder bestehen, nicht an einem Schalter im Fake.
struct Zone {
    signer: DnssecSigner,
    dnskey: DNSKEY,
    damage: Damage,
}

impl Zone {
    fn new(damage: Damage) -> Self {
        let der = Ed25519SigningKey::generate_pkcs8().expect("Schlüssel erzeugbar");
        let key = Ed25519SigningKey::from_pkcs8(&der).expect("Schlüssel lesbar");
        let public = key.to_public_key().expect("öffentlicher Teil");
        let dnskey = DNSKEY::from_key(&public);
        let signer = DnssecSigner::new(
            dnskey.clone(),
            Box::new(key),
            name(ZONE),
            Duration::from_secs(3600),
        );
        Self {
            signer,
            dnskey,
            damage,
        }
    }

    /// Der öffentliche Schlüssel als Vertrauensanker.
    fn trust_anchors(&self) -> Arc<TrustAnchors> {
        let mut anchors = TrustAnchors::empty();
        let public = self
            .signer
            .key()
            .to_public_key()
            .expect("öffentlicher Teil");
        // Mit Namen, nicht namenlos: seit hickory-net 0.26.3 wird beim Prüfen
        // der Name des Ankers verglichen (`contains_with_name`), und `insert`
        // legt einen Anker für die Root an — der deckt `example.test.` nicht.
        anchors.insert_with_name(&public, name(ZONE).into());
        Arc::new(anchors)
    }

    /// Signiert eine RRSet und hängt Records plus RRSIG in die Antwort.
    fn signed_into(&self, section: &mut Vec<Record>, rrset: &RecordSet, sign: bool) {
        for record in rrset.records_without_rrsigs() {
            section.push(record.clone());
        }
        if !sign {
            return;
        }
        // Der Beginn der Gültigkeit liegt bewusst eine Minute in der
        // Vergangenheit: eine Signatur, die exakt jetzt beginnt, gilt je nach
        // Rundung der Sekunden noch nicht.
        let inception = time::OffsetDateTime::now_utc() - time::Duration::minutes(1);
        let mut rrsig = RRSIG::from_rrset(rrset, DNSClass::IN, inception, &self.signer)
            .expect("RRSIG erzeugbar");
        let damaged = |record_type: RecordType| match self.damage {
            Damage::BrokenSignature => record_type == RecordType::A,
            Damage::BrokenCname => record_type == RecordType::CNAME,
            Damage::BrokenProof => {
                record_type == RecordType::NSEC || record_type == RecordType::NSEC3
            }
            Damage::None | Damage::MissingSignature => false,
        };
        if damaged(rrset.record_type()) {
            rrsig = broken(&rrsig);
        }
        section.push(Record::from_rdata(
            rrset.name().clone(),
            rrset.ttl(),
            RData::DNSSEC(DNSSECRData::RRSIG(rrsig)),
        ));
    }

    fn answer(&self, request: &Message) -> Message {
        let mut response = Message::response(request.metadata.id, OpCode::Query);
        response.queries = request.queries.clone();
        response.metadata.authoritative = true;

        let Some(query) = request.queries.first() else {
            response.metadata.response_code = ResponseCode::FormErr;
            return response;
        };

        match (query.name().to_lowercase(), query.query_type()) {
            (name, RecordType::DNSKEY) if name == self.zone() => {
                let mut rrset = RecordSet::new(self.zone(), RecordType::DNSKEY, 0);
                rrset.add_rdata(RData::DNSSEC(DNSSECRData::DNSKEY(self.dnskey.clone())));
                rrset.set_ttl(3600);
                self.signed_into(&mut response.answers, &rrset, true);
            }
            (name, RecordType::A) if name == self.host() => self.host_a(&mut response),
            (name, RecordType::AAAA) if name == self.host() => self.host_nodata(&mut response),
            (name, RecordType::A | RecordType::AAAA) if name == self.alias() => {
                let mut rrset = RecordSet::new(self.alias(), RecordType::CNAME, 0);
                rrset.add_rdata(RData::CNAME(CNAME(self.host())));
                rrset.set_ttl(300);
                self.signed_into(&mut response.answers, &rrset, true);
                if query.query_type() == RecordType::A {
                    self.host_a(&mut response);
                } else {
                    self.host_nodata(&mut response);
                }
            }
            (name, RecordType::A) if name == self.wild_alias() => {
                let mut rrset = RecordSet::new(self.wild_alias(), RecordType::CNAME, 0);
                rrset.add_rdata(RData::CNAME(CNAME(self.wild_target())));
                rrset.set_ttl(300);
                self.signed_into(&mut response.answers, &rrset, true);
                self.wildcard_a(&mut response, &self.wild_target());
            }
            (name, RecordType::A) if name == self.wild_target() => {
                self.wildcard_a(&mut response, &self.wild_target());
            }
            // Alles andere existiert in dieser Zone nicht. Ein DS-Lookup landet
            // hier — beim Trust Anchor wird er gar nicht erst gestellt.
            _ => response.metadata.response_code = ResponseCode::NXDomain,
        }
        response
    }

    fn host_a(&self, response: &mut Message) {
        let mut rrset = RecordSet::new(self.host(), RecordType::A, 0);
        rrset.add_rdata(RData::A(A::new(192, 0, 2, 42)));
        rrset.set_ttl(300);
        self.signed_into(
            &mut response.answers,
            &rrset,
            self.damage != Damage::MissingSignature,
        );
    }

    fn host_nodata(&self, response: &mut Message) {
        let mut soa = RecordSet::new(self.zone(), RecordType::SOA, 0);
        soa.add_rdata(RData::SOA(SOA::new(
            name("ns.example.test."),
            name("hostmaster.example.test."),
            1,
            3600,
            600,
            86400,
            300,
        )));
        soa.set_ttl(300);
        self.signed_into(&mut response.authorities, &soa, true);

        let mut nsec = RecordSet::new(self.host(), RecordType::NSEC, 0);
        nsec.add_rdata(RData::DNSSEC(DNSSECRData::NSEC(NSEC::new_cover_self(
            self.zone(),
            [RecordType::A],
        ))));
        nsec.set_ttl(300);
        self.signed_into(&mut response.authorities, &nsec, true);
    }

    fn wildcard_a(&self, response: &mut Message, owner: &Name) {
        let mut rrset = RecordSet::new(name(WILD_OWNER), RecordType::A, 0);
        rrset.add_rdata(RData::A(A::new(192, 0, 2, 99)));
        rrset.set_ttl(300);
        response.answers.push(Record::from_rdata(
            owner.clone(),
            300,
            RData::A(A::new(192, 0, 2, 99)),
        ));
        if self.damage == Damage::MissingSignature {
            return;
        }
        let inception = time::OffsetDateTime::now_utc() - time::Duration::minutes(1);
        let mut rrsig = RRSIG::from_rrset(&rrset, DNSClass::IN, inception, &self.signer)
            .expect("RRSIG erzeugbar");
        if self.damage == Damage::BrokenSignature {
            rrsig = broken(&rrsig);
        }
        response.answers.push(Record::from_rdata(
            owner.clone(),
            300,
            RData::DNSSEC(DNSSECRData::RRSIG(rrsig)),
        ));
        self.wildcard_proof(owner, &mut response.authorities);
    }

    fn wildcard_proof(&self, target: &Name, section: &mut Vec<Record>) {
        let salt = Vec::new();
        let hash = Nsec3HashAlgorithm::SHA1
            .hash(&salt, target, 0)
            .expect("Hash erzeugbar");
        let hashed = hash.as_ref().to_vec();
        let owner = name(&format!(
            "{}.example.test.",
            predecessor(&base32_of(&hashed))
        ));
        let nsec3 = NSEC3::try_new(
            Nsec3HashAlgorithm::SHA1,
            false,
            0,
            salt,
            successor(&hashed),
            Vec::<RecordType>::new(),
        )
        .expect("NSEC3 erzeugbar");
        let mut rrset = RecordSet::new(owner, RecordType::NSEC3, 0);
        rrset.add_rdata(RData::DNSSEC(DNSSECRData::NSEC3(nsec3)));
        rrset.set_ttl(300);
        self.signed_into(section, &rrset, true);
    }

    fn wild_alias(&self) -> Name {
        name(WILD_ALIAS).to_lowercase()
    }

    fn wild_target(&self) -> Name {
        name(WILD_TARGET).to_lowercase()
    }

    fn alias(&self) -> Name {
        name(ALIAS).to_lowercase()
    }

    fn zone(&self) -> Name {
        name(ZONE).to_lowercase()
    }

    fn host(&self) -> Name {
        name(HOST).to_lowercase()
    }
}

/// Verdreht ein Bit in der Signatur.
///
/// Genau das, was ein Angreifer hinterlässt, der den Inhalt ändert, aber die
/// Signatur nicht neu erzeugen kann.
fn broken(rrsig: &RRSIG) -> RRSIG {
    let mut bytes = rrsig.sig().to_vec();
    if let Some(first) = bytes.first_mut() {
        *first ^= 0xff;
    }
    RRSIG::from_sig(rrsig.input().clone(), bytes)
}

fn base32_of(hash: &[u8]) -> String {
    NSEC3::try_new(
        Nsec3HashAlgorithm::SHA1,
        false,
        0,
        Vec::new(),
        hash.to_vec(),
        Vec::<RecordType>::new(),
    )
    .expect("NSEC3 erzeugbar")
    .next_hashed_owner_name_base32()
    .expect("base32-Label")
    .to_string()
}

fn predecessor(label: &str) -> String {
    const ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuv";
    let mut digits: Vec<usize> = label
        .bytes()
        .map(|byte| {
            ALPHABET
                .iter()
                .position(|candidate| *candidate == byte)
                .expect("base32hex")
        })
        .collect();
    for digit in digits.iter_mut().rev() {
        if *digit > 0 {
            *digit -= 1;
            break;
        }
        *digit = ALPHABET.len() - 1;
    }
    digits
        .into_iter()
        .map(|digit| ALPHABET[digit] as char)
        .collect()
}

fn successor(hash: &[u8]) -> Vec<u8> {
    let mut next = hash.to_vec();
    for byte in next.iter_mut().rev() {
        let (value, carry) = byte.overflowing_add(1);
        *byte = value;
        if !carry {
            break;
        }
    }
    next
}

/// Ein `DnsHandle`, der die Zone bedient, statt über das Netz zu gehen.
#[derive(Clone)]
struct FakeUpstream(Arc<Zone>);

impl DnsHandle for FakeUpstream {
    type Response = futures_util::stream::Once<
        futures_util::future::Ready<Result<DnsResponse, hickory_net::NetError>>,
    >;
    type Runtime = TokioRuntimeProvider;

    fn send(&self, request: DnsRequest) -> Self::Response {
        let response = self.0.answer(&request);
        futures_util::stream::once(futures_util::future::ready(
            DnsResponse::from_message(response)
                .map_err(|e| hickory_net::NetError::from(e.to_string())),
        ))
    }
}

fn validating(damage: Damage) -> DnssecDnsHandle<FakeUpstream> {
    let zone = Arc::new(Zone::new(damage));
    let anchors = zone.trust_anchors();
    DnssecDnsHandle::with_trust_anchor(FakeUpstream(zone), anchors)
}

async fn send(
    handle: &DnssecDnsHandle<FakeUpstream>,
    host: &str,
    record_type: RecordType,
) -> Result<DnsResponse, hickory_net::NetError> {
    let mut request = Message::query();
    request.add_query(hickory_proto::op::Query::query(name(host), record_type));
    let mut stream = handle.send(DnsRequest::new(
        request,
        hickory_proto::op::DnsRequestOptions::default(),
    ));
    stream.next().await.expect("eine Antwort")
}

/// Fragt `www.example.test.` durch die Validierung und gibt die Antwort zurück.
async fn resolve(damage: Damage) -> Message {
    send(&validating(damage), HOST, RecordType::A)
        .await
        .expect("die Antwort ist dekodierbar")
        .into_message()
}

async fn verdict_like_the_transport(
    damage: Damage,
    host: &str,
    record_type: RecordType,
) -> Verdict {
    let handle = validating(damage);
    match send(&handle, host, record_type).await {
        Ok(response) => dnssec::verdict(&response.into_message()),
        Err(error) => {
            let (verdict, recovered) =
                dnssec::from_error(&error).expect("ein Urteil, kein Ausfall");
            if verdict != Verdict::Bogus {
                return verdict;
            }
            match dnssec::recheck_chain_end(&handle, &recovered, false).await {
                Some((verdict, _)) => verdict,
                None => Verdict::Bogus,
            }
        }
    }
}

#[tokio::test]
async fn a_valid_signature_is_secure_and_passes() {
    let response = resolve(Damage::None).await;
    let verdict = dnssec::verdict(&response);
    assert_eq!(verdict, Verdict::Secure, "{response:?}");
    assert!(!verdict.must_be_dropped());
    assert!(
        response
            .answers
            .iter()
            .any(|record| record.record_type() == RecordType::A),
        "die eigentliche Antwort fehlt"
    );
}

#[tokio::test]
async fn a_broken_signature_is_bogus_and_is_dropped() {
    let response = resolve(Damage::BrokenSignature).await;
    let verdict = dnssec::verdict(&response);
    assert_eq!(verdict, Verdict::Bogus, "{response:?}");
    assert!(
        verdict.must_be_dropped(),
        "eine gefälschte Antwort käme durch"
    );
}

#[tokio::test]
async fn a_missing_signature_in_a_signed_zone_is_bogus() {
    // Der interessanteste der drei: die Antwort ist für sich genommen
    // unauffällig. Nur weil die Zone nachweislich signiert ist, ist das Fehlen
    // der Signatur ein Befund und kein unsignierter Normalfall.
    let response = resolve(Damage::MissingSignature).await;
    let verdict = dnssec::verdict(&response);
    assert_eq!(verdict, Verdict::Bogus, "{response:?}");
    assert!(verdict.must_be_dropped());
}

#[tokio::test]
async fn the_signatures_do_not_reach_a_client_that_did_not_ask_for_them() {
    // RFC 4035 §3.2.1. Wir haben selbst nachgerechnet; dem Client die Kette
    // trotzdem mitzuschicken kostet je Antwort ein paar hundert Byte.
    let mut response = resolve(Damage::None).await;
    assert!(
        response
            .answers
            .iter()
            .any(|record| record.record_type() == RecordType::RRSIG),
        "der Aufbau des Tests stimmt nicht: es gibt gar keine Signatur"
    );

    let removed = dnssec::strip_records(&mut response);
    assert!(removed > 0);
    assert!(
        response
            .answers
            .iter()
            .all(|record| !record.record_type().is_dnssec())
    );
    assert!(
        response
            .answers
            .iter()
            .any(|record| record.record_type() == RecordType::A),
        "mit den Signaturen ist die Antwort verschwunden"
    );
}

#[tokio::test]
async fn what_each_client_gets_is_decided_per_client() {
    // Der Cache hält die vollständige Antwort; zugeschnitten wird erst beim
    // Ausliefern (`dnssec::for_client`). Sonst bekäme der Zweite, was der
    // Erste angefordert hat.
    let cached = resolve(Damage::None).await;
    assert!(
        cached
            .answers
            .iter()
            .any(|record| record.record_type() == RecordType::RRSIG),
        "der Aufbau des Tests stimmt nicht: es gibt gar keine Signatur"
    );

    let mut plain = Message::query();
    plain.add_query(hickory_proto::op::Query::query(name(HOST), RecordType::A));
    let mut with_do = plain.clone();
    let mut edns = hickory_proto::op::Edns::new();
    edns.enable_dnssec();
    with_do.set_edns(edns);

    let mut without = cached.clone();
    dnssec::for_client(&plain, &mut without);
    assert!(
        without
            .answers
            .iter()
            .all(|record| !record.record_type().is_dnssec()),
        "der Client ohne DO bekam Signaturen"
    );

    let mut asked = cached;
    dnssec::for_client(&with_do, &mut asked);
    assert!(
        asked
            .answers
            .iter()
            .any(|record| record.record_type() == RecordType::RRSIG),
        "dem Client mit DO fehlt die Kette"
    );
}

#[tokio::test]
async fn a_cname_to_a_name_without_the_type_is_not_bogus() {
    let verdict = verdict_like_the_transport(Damage::None, ALIAS, RecordType::AAAA).await;
    assert_eq!(verdict, Verdict::Secure);
}

#[tokio::test]
async fn the_positive_answer_behind_a_cname_stays_secure() {
    let verdict = verdict_like_the_transport(Damage::None, ALIAS, RecordType::A).await;
    assert_eq!(verdict, Verdict::Secure);
}

#[tokio::test]
async fn a_broken_cname_in_front_of_nodata_stays_bogus() {
    let verdict = verdict_like_the_transport(Damage::BrokenCname, ALIAS, RecordType::AAAA).await;
    assert_eq!(verdict, Verdict::Bogus);
}

#[tokio::test]
async fn a_broken_proof_behind_a_cname_stays_bogus() {
    let verdict = verdict_like_the_transport(Damage::BrokenProof, ALIAS, RecordType::AAAA).await;
    assert_eq!(verdict, Verdict::Bogus);
}

#[tokio::test]
async fn a_wildcard_answer_behind_a_cname_is_not_bogus() {
    let verdict = verdict_like_the_transport(Damage::None, WILD_ALIAS, RecordType::A).await;
    assert_eq!(verdict, Verdict::Secure);
}

#[tokio::test]
async fn a_broken_wildcard_proof_behind_a_cname_stays_bogus() {
    let verdict = verdict_like_the_transport(Damage::BrokenProof, WILD_ALIAS, RecordType::A).await;
    assert_eq!(verdict, Verdict::Bogus);
}

const LEAKED: &str = "leak-probe.example.test.";

#[derive(Clone, Default)]
struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("Puffer nicht vergiftet")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

async fn diagnostics_with(rust_log: Option<&str>) -> String {
    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(alpendns::logging::diagnostics_filter(rust_log))
        .with_writer(captured.clone())
        .with_ansi(false)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let _ = send(&validating(Damage::None), LEAKED, RecordType::A).await;

    let bytes = captured.0.lock().expect("Puffer nicht vergiftet").clone();
    String::from_utf8(bytes).expect("UTF-8")
}

#[tokio::test]
async fn no_query_name_from_hickory_reaches_the_log_by_default() {
    let log = diagnostics_with(None).await;
    assert!(!log.contains("leak-probe"), "{log}");
}

#[tokio::test]
async fn rust_log_debug_alone_does_not_let_hickory_through() {
    let log = diagnostics_with(Some("debug")).await;
    assert!(!log.contains("leak-probe"), "{log}");
}

#[tokio::test]
async fn rust_log_debug_with_hickory_named_lets_hickory_through() {
    let log = diagnostics_with(Some("debug,hickory=debug")).await;
    assert!(log.contains("leak-probe"), "{log}");
}
