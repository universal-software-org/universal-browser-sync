//! Pairing against a hostile relay. The server is the only thing between the two devices, so
//! these tests put a proxy in front of the real one that can read, rewrite, replay and drop any
//! message of the exchange, while the offering and joining devices are the real client doing the
//! real key exchange.
//!
//! What must hold, whatever the relay does:
//! - the new device ends up holding the account's key or nothing, never another key;
//! - a relay that swaps the devices' public keys leaves them showing different six-digit
//!   numbers, so the person typing the number refuses it;
//! - the account key is in no byte the relay sees, even in a pairing that succeeds;
//! - the new device's key is revealed only after the existing device's key has reached it, so a
//!   relay cannot choose one after seeing the other.
//!
//! `UBS_FUZZ_CASES` sets how many random tamperings the property test tries (default 100) and
//! `UBS_FUZZ_SEED` replays a run.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use ubs_client::{Client, JoinedPairing, Session};
use ubs_crypto::pairing::PairingKeypair;
use ubs_proto::{Browser, DeviceMeta, PairingJoin, PairingResult, PairingReveal, PairingStatus};
use ubs_server::config::{Limits, RateConfig, Registration};
use ubs_server::{AppState, Settings, Store};

const PASS: &str = "correct horse battery staple";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Dir {
    /// A device's request on its way to the server.
    Request,
    /// The server's answer on its way back.
    Response,
}

/// One message passing through the relay, open to being changed.
struct Hop {
    dir: Dir,
    method: String,
    path: String,
    body: Vec<u8>,
    /// Answer with this instead of passing a request on, or instead of the server's answer.
    replace: Option<(u16, Vec<u8>)>,
}

impl Hop {
    /// The last path segment (`join`, `respond`, `result`, ...) or the channel ID for the status poll.
    fn step(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or("")
    }

    /// Changes the body if it holds a `T`.
    fn edit<T: Serialize + DeserializeOwned>(&mut self, f: impl FnOnce(&mut T)) {
        if let Ok(mut value) = serde_json::from_slice::<T>(&self.body) {
            f(&mut value);
            self.body = serde_json::to_vec(&value).unwrap();
        }
    }
}

type Hook = Arc<dyn Fn(&mut Hop) + Send + Sync>;

/// What the relay saw: `(direction, method, path, body)` as the devices and the server sent them.
type Log = Vec<(Dir, String, String, Vec<u8>)>;

struct Relay {
    upstream: String,
    hook: Mutex<Hook>,
    seen: Mutex<Log>,
    http: reqwest::Client,
}

async fn relay(State(relay): State<Arc<Relay>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let body = axum::body::to_bytes(body, 1 << 20).await.unwrap().to_vec();
    let path = parts
        .uri
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .to_owned();
    let hook = relay.hook.lock().unwrap().clone();
    let mut hop = Hop {
        dir: Dir::Request,
        method: parts.method.to_string(),
        path: path.clone(),
        body,
        replace: None,
    };
    relay.seen.lock().unwrap().push((
        Dir::Request,
        hop.method.clone(),
        path.clone(),
        hop.body.clone(),
    ));
    hook(&mut hop);
    let (status, answer, content_type) = if let Some((status, body)) = hop.replace.take() {
        (status, body, "application/json".to_owned())
    } else {
        let mut headers = HeaderMap::new();
        for (name, value) in &parts.headers {
            if !matches!(name.as_str(), "host" | "content-length") {
                headers.insert(name.clone(), value.clone());
            }
        }
        let upstream = relay
            .http
            .request(parts.method.clone(), format!("{}{path}", relay.upstream))
            .headers(headers)
            .body(hop.body.clone())
            .send()
            .await
            .unwrap();
        let status = upstream.status().as_u16();
        let content_type = upstream
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/json")
            .to_owned();
        let body = upstream.bytes().await.unwrap().to_vec();
        (status, body, content_type)
    };
    relay.seen.lock().unwrap().push((
        Dir::Response,
        hop.method.clone(),
        path.clone(),
        answer.clone(),
    ));
    let mut back = Hop {
        dir: Dir::Response,
        method: hop.method,
        path,
        body: answer,
        replace: None,
    };
    hook(&mut back);
    let (status, body) = back.replace.take().unwrap_or((status, back.body));
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap())
        .header("content-type", content_type)
        .body(Body::from(body))
        .unwrap()
}

struct Lab {
    /// The relay's address, which both devices are told is the server.
    url: String,
    relay: Arc<Relay>,
    /// The account's signed-in device, talking to the server through the relay.
    existing: Session,
    _dir: std::path::PathBuf,
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self._dir);
    }
}

fn device(name: &str) -> DeviceMeta {
    DeviceMeta {
        name: name.into(),
        browser: Browser::Firefox,
        files: false,
    }
}

impl Lab {
    async fn new() -> Lab {
        let dir = std::env::temp_dir().join(format!("ubs-relay-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::connect(dir.join("relay.db"), 4).await.unwrap();
        let settings = Settings {
            cell: "c7".into(),
            server_secret: b"test-secret-test-secret-test-secret".to_vec(),
            registration: Registration::Open,
            limits: Limits {
                rates: RateConfig {
                    auth_requests_per_minute: 1_000_000,
                    requests_per_minute: 10_000_000,
                    ..Limits::default().rates
                },
                ..Limits::default()
            },
            trust_proxy: false,
            metrics: false,
            invite_codes: vec![],
        };
        let header_timeout = settings.limits.request_header_timeout;
        let (router, _) = ubs_server::app(AppState::new(store, settings));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(ubs_server::serve(
            listener,
            router,
            header_timeout,
            std::future::pending(),
        ));
        let relay_state = Arc::new(Relay {
            upstream: upstream.clone(),
            hook: Mutex::new(Arc::new(|_| {})),
            seen: Mutex::new(vec![]),
            http: reqwest::Client::new(),
        });
        let app = Router::new()
            .fallback(relay)
            .with_state(relay_state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let (direct, _) = Session::signup(
            Client::new(&upstream),
            "relay@example.com",
            PASS,
            device("Desktop"),
        )
        .await
        .unwrap();
        let existing = Session {
            client: Client::new(&url).with_token(direct.device_token()),
            login: direct.login.clone(),
            device_id: direct.device_id.clone(),
            account_key: ubs_crypto::AccountKey::from_slice(direct.account_key.as_bytes()).unwrap(),
        };
        Lab {
            url,
            relay: relay_state,
            existing,
            _dir: dir,
        }
    }

    /// Runs one whole pairing with `hook` on the wire.
    async fn pair(&self, hook: impl Fn(&mut Hop) + Send + Sync + 'static) -> Outcome {
        *self.relay.hook.lock().unwrap() = Arc::new(hook);
        self.relay.seen.lock().unwrap().clear();
        let account_key = self.existing.account_key.as_bytes().to_vec();
        let outcome = self.drive().await;
        // Whatever happened, the account key itself never crossed the relay.
        let seen = self.relay.seen.lock().unwrap();
        let b64 = |e: &base64::engine::GeneralPurpose| base64::Engine::encode(e, &account_key);
        let forms = [
            account_key.clone(),
            b64(&base64::engine::general_purpose::STANDARD).into_bytes(),
            b64(&base64::engine::general_purpose::URL_SAFE_NO_PAD).into_bytes(),
            b64(&base64::engine::general_purpose::URL_SAFE).into_bytes(),
        ];
        for (_, _, path, body) in seen.iter() {
            for form in &forms {
                assert!(
                    !body.windows(form.len()).any(|w| w == form.as_slice()),
                    "the account key crossed the relay in {path}"
                );
            }
        }
        outcome
    }

    async fn drive(&self) -> Outcome {
        macro_rules! step {
            ($e:expr) => {
                match $e {
                    Ok(v) => v,
                    Err(e) => return Outcome::Failed(e.to_string()),
                }
            };
        }
        let mut offer = step!(self.existing.offer_pairing(device("Desktop")).await);
        let mut joined = step!(
            JoinedPairing::join(
                Client::new(&self.url),
                &offer.code.to_string(),
                device("Phone")
            )
            .await
        );
        // The person at the existing device keeps it polling; so does the new device.
        for _ in 0..4 {
            let offered = step!(offer.poll().await);
            let _ = step!(joined.poll().await);
            if offered {
                break;
            }
        }
        let Some(shown) = joined.sas().map(str::to_owned) else {
            return Outcome::Failed("the numbers never came".into());
        };
        if !offer.check_sas(&shown) {
            return Outcome::Mismatch;
        }
        step!(offer.approve(None).await);
        match step!(joined.poll().await) {
            Some((session, _)) => Outcome::Paired(session.account_key.as_bytes().to_vec()),
            None => Outcome::Failed("approved but nothing arrived".into()),
        }
    }

    /// What the relay saw, in order.
    fn seen(&self) -> Log {
        self.relay.seen.lock().unwrap().clone()
    }
}

#[derive(Debug)]
enum Outcome {
    /// The pairing stopped with an error, and the new device holds nothing.
    Failed(String),
    /// Both devices finished the exchange but show different numbers.
    Mismatch,
    /// The new device holds this account key.
    Paired(Vec<u8>),
}

impl Outcome {
    fn assert_safe(&self, lab: &Lab) {
        if let Outcome::Paired(key) = self {
            assert_eq!(key.as_slice(), lab.existing.account_key.as_bytes());
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_honest_relay_pairs_and_sees_no_key() {
    let lab = Lab::new().await;
    let outcome = lab.pair(|_| {}).await;
    assert!(matches!(outcome, Outcome::Paired(_)), "{outcome:?}");
    outcome.assert_safe(&lab);
}

fn sha(bytes: &[u8]) -> Vec<u8> {
    Sha256::digest(bytes).to_vec()
}

fn is_step(hop: &Hop, dir: Dir, step: &str) -> bool {
    hop.dir == dir && hop.path.contains("/pairing") && hop.step() == step
}

fn not_paired(outcome: &Outcome, lab: &Lab) {
    outcome.assert_safe(lab);
    assert!(
        !matches!(outcome, Outcome::Paired(_)),
        "the attack went unnoticed: {outcome:?}"
    );
}

/// A relay between the two devices that gives each one a key of its own making. Both finish
/// the exchange, and the numbers they show differ, so the person typing refuses.
#[tokio::test(flavor = "multi_thread")]
async fn swapped_keys_show_different_numbers() {
    let lab = Lab::new().await;
    let toward_existing = PairingKeypair::generate().public_bytes().to_vec();
    let toward_new = PairingKeypair::generate().public_bytes().to_vec();
    let outcome = lab
        .pair(move |hop| {
            if is_step(hop, Dir::Request, "join") {
                hop.edit::<PairingJoin>(|j| j.public_key_hash = sha(&toward_existing));
            } else if is_step(hop, Dir::Request, "reveal") {
                hop.edit::<PairingReveal>(|r| r.public_key = toward_existing.clone());
            } else if is_step(hop, Dir::Response, "result") {
                hop.edit::<PairingResult>(|r| {
                    if r.existing_public_key.is_some() {
                        r.existing_public_key = Some(toward_new.clone());
                    }
                });
            }
        })
        .await;
    assert!(matches!(outcome, Outcome::Mismatch), "{outcome:?}");
}

/// Only the existing device's key is replaced on its way to the new device.
#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_key_for_the_new_device_is_noticed() {
    let lab = Lab::new().await;
    let other = PairingKeypair::generate().public_bytes().to_vec();
    let outcome = lab
        .pair(move |hop| {
            if is_step(hop, Dir::Response, "result") {
                hop.edit::<PairingResult>(|r| {
                    if r.existing_public_key.is_some() {
                        r.existing_public_key = Some(other.clone());
                    }
                });
            }
        })
        .await;
    not_paired(&outcome, &lab);
}

/// The new device's key is changed after it committed to the first.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_other_than_the_committed_one_is_refused() {
    let lab = Lab::new().await;
    let other = PairingKeypair::generate().public_bytes().to_vec();
    let outcome = lab
        .pair(move |hop| {
            if is_step(hop, Dir::Request, "reveal") {
                hop.edit::<PairingReveal>(|r| r.public_key = other.clone());
            }
        })
        .await;
    not_paired(&outcome, &lab);
    // A relay that hands the existing device another key than the one committed to: the client
    // checks it itself, whatever the server would have said.
    let outcome = lab
        .pair(move |hop| {
            if hop.dir == Dir::Response && hop.method == "GET" && hop.step() != "result" {
                hop.edit::<PairingStatus>(|s| {
                    if let Some(key) = s.new_public_key.as_mut() {
                        key[0] ^= 1;
                    }
                });
            }
        })
        .await;
    match &outcome {
        Outcome::Failed(why) => assert!(why.contains("does not match its commitment"), "{why}"),
        other => panic!("expected the other key to be refused: {other:?}"),
    }
}

/// The commitment the existing device saw first is the one that counts.
#[tokio::test(flavor = "multi_thread")]
async fn a_commitment_that_changes_is_refused() {
    let lab = Lab::new().await;
    let seen = Arc::new(Mutex::new(0));
    let outcome = lab
        .pair(move |hop| {
            if hop.dir == Dir::Response
                && hop.method == "GET"
                && hop.path.contains("/pairing/")
                && hop.step() != "result"
            {
                hop.edit::<PairingStatus>(|s| {
                    if let Some(hash) = s.new_public_key_hash.as_mut() {
                        let mut n = seen.lock().unwrap();
                        *n += 1;
                        if *n > 1 {
                            hash[0] ^= 1;
                        }
                    }
                });
            }
        })
        .await;
    match &outcome {
        Outcome::Failed(why) => assert!(why.contains("commitment changed"), "{why}"),
        other => panic!("expected the changed commitment to be refused: {other:?}"),
    }
}

/// A relay that holds back the existing device's key never gets the new device's: it is sent
/// only once the other has arrived, so a relay cannot choose its key after seeing it.
#[tokio::test(flavor = "multi_thread")]
async fn the_new_device_reveals_nothing_before_it_has_the_other_key() {
    let lab = Lab::new().await;
    let outcome = lab
        .pair(|hop| {
            if is_step(hop, Dir::Response, "result") {
                hop.edit::<PairingResult>(|r| r.existing_public_key = None);
            }
        })
        .await;
    not_paired(&outcome, &lab);
    assert!(
        !lab.seen()
            .iter()
            .any(|(_, _, path, _)| path.ends_with("/reveal")),
        "the new device revealed its key without the other"
    );
}

/// In an honest run, each key goes out only after what it must follow.
#[tokio::test(flavor = "multi_thread")]
async fn keys_are_sent_in_the_order_that_stops_grinding() {
    let lab = Lab::new().await;
    assert!(matches!(lab.pair(|_| {}).await, Outcome::Paired(_)));
    let seen = lab.seen();
    let at = |dir: Dir, tail: &str, with_key: bool| {
        seen.iter().position(|(d, _, path, body)| {
            *d == dir
                && path.ends_with(tail)
                && (!with_key || String::from_utf8_lossy(body).contains("existing_public_key\":\""))
        })
    };
    let join = at(Dir::Request, "/join", false).unwrap();
    let respond = at(Dir::Request, "/respond", false).unwrap();
    let key_reaches_new_device = at(Dir::Response, "/result", true).unwrap();
    let reveal = at(Dir::Request, "/reveal", false).unwrap();
    assert!(
        join < respond,
        "the existing key was sent before the commitment"
    );
    assert!(
        key_reaches_new_device < reveal,
        "the new device revealed before it had the existing key"
    );
}

/// Keys that are no use (all zeros, from either side) don't make a pairing.
#[tokio::test(flavor = "multi_thread")]
async fn keys_of_no_strength_are_refused() {
    let lab = Lab::new().await;
    let outcome = lab
        .pair(|hop| {
            if is_step(hop, Dir::Response, "result") {
                hop.edit::<PairingResult>(|r| {
                    if r.existing_public_key.is_some() {
                        r.existing_public_key = Some(vec![0; 32]);
                    }
                });
            }
        })
        .await;
    assert!(
        matches!(outcome, Outcome::Failed(_)),
        "a key of no strength was taken: {outcome:?}"
    );
    let outcome = lab
        .pair(|hop| {
            if is_step(hop, Dir::Request, "join") {
                hop.edit::<PairingJoin>(|j| j.public_key_hash = sha(&[0; 32]));
            } else if is_step(hop, Dir::Request, "reveal") {
                hop.edit::<PairingReveal>(|r| r.public_key = vec![0; 32]);
            }
        })
        .await;
    assert!(
        matches!(outcome, Outcome::Failed(_)),
        "a key of no strength was taken: {outcome:?}"
    );
}

/// The sealed account key from one pairing, played into another, opens nothing; nor does a
/// changed one.
#[tokio::test(flavor = "multi_thread")]
async fn a_replayed_or_changed_sealed_key_opens_nothing() {
    let lab = Lab::new().await;
    let kept = Arc::new(Mutex::new(None::<Vec<u8>>));
    let keep = kept.clone();
    assert!(matches!(
        lab.pair(move |hop| {
            if is_step(hop, Dir::Request, "complete") {
                hop.edit::<ubs_proto::PairingComplete>(|c| {
                    *keep.lock().unwrap() = Some(c.sealed.clone())
                });
            }
        })
        .await,
        Outcome::Paired(_)
    ));
    let old = kept
        .lock()
        .unwrap()
        .clone()
        .expect("the first pairing sealed a key");
    let outcome = lab
        .pair(move |hop| {
            if is_step(hop, Dir::Response, "result") {
                hop.edit::<PairingResult>(|r| {
                    if r.sealed.is_some() {
                        r.sealed = Some(old.clone());
                    }
                });
            }
        })
        .await;
    not_paired(&outcome, &lab);
    let outcome = lab
        .pair(|hop| {
            if is_step(hop, Dir::Response, "result") {
                hop.edit::<PairingResult>(|r| {
                    if let Some(sealed) = r.sealed.as_mut() {
                        let last = sealed.len() - 1;
                        sealed[last] ^= 1;
                    }
                });
            }
        })
        .await;
    not_paired(&outcome, &lab);
}

/// What the offer says about the account is sealed under the code: a relay can't change it.
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_offer_is_not_joined() {
    let lab = Lab::new().await;
    let outcome = lab
        .pair(|hop| {
            if is_step(hop, Dir::Response, "join") {
                hop.edit::<ubs_proto::PairingJoined>(|j| {
                    let last = j.existing_meta.len() - 1;
                    j.existing_meta[last] ^= 1;
                });
            }
        })
        .await;
    match outcome {
        Outcome::Failed(why) => assert!(why.contains("unreadable pairing offer"), "{why}"),
        other => panic!("{other:?}"),
    }
}

/// One byte changed anywhere in the pairing's traffic, either way, leaves the new device with
/// the account key or with nothing; it never panics a device.
#[tokio::test(flavor = "multi_thread")]
async fn any_single_change_leaves_the_key_or_nothing() {
    use proptest::strategy::{Strategy, ValueTree};
    use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};

    let cases: usize = std::env::var("UBS_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
    let seed = std::env::var("UBS_FUZZ_SEED").unwrap_or_else(|_| uuid::Uuid::new_v4().to_string());
    println!("UBS_FUZZ_SEED={seed}");
    let mut runner = TestRunner::new_with_rng(
        Config::default(),
        TestRng::from_seed(RngAlgorithm::ChaCha, &sha(seed.as_bytes())),
    );
    let lab = Lab::new().await;
    let change = (
        0usize..24,
        proptest::prelude::any::<proptest::sample::Index>(),
        1u8..,
        0u8..3,
    );
    let (mut paired, mut mismatched, mut failed) = (0, 0, 0);
    for _ in 0..cases {
        let (nth, at, xor, how) = change.new_tree(&mut runner).unwrap().current();
        let count = Arc::new(Mutex::new(0usize));
        let outcome = lab
            .pair(move |hop| {
                if !hop.path.contains("/pairing") || hop.body.is_empty() {
                    return;
                }
                let mut n = count.lock().unwrap();
                *n += 1;
                if *n - 1 != nth {
                    return;
                }
                let i = at.index(hop.body.len());
                match how {
                    0 => hop.body[i] ^= xor,
                    1 => hop.body.truncate(i),
                    _ => {
                        let dup = hop.body[i];
                        hop.body.insert(i, dup);
                    }
                }
            })
            .await;
        outcome.assert_safe(&lab);
        match outcome {
            Outcome::Paired(_) => paired += 1,
            Outcome::Mismatch => mismatched += 1,
            Outcome::Failed(_) => failed += 1,
        }
    }
    println!("paired {paired}, numbers differed {mismatched}, stopped {failed}");
}
