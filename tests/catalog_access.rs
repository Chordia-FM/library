//! Who may read which library's catalog on a server that belongs to a Hub.
//!
//! The rule: a capability token opens the one library the Hub signed it for, and nothing else. The
//! desktop app's local session is exempt from it (see `embedded.rs`), so this pins that the
//! exemption stays there and a signed token never gets it, whatever it says.
//!
//! Real tokens, checked the real way: the test plays the Hub, signs with its own key and serves the
//! public half where the library fetches it.

use std::path::Path;

use base64::Engine;
use chordia_contracts::auth::{CapabilityAction, CapabilityClaims, ResourceRef};
use chordia_contracts::library::PermissionLevel;
use chordia_library::config::Config;
use chordia_library::http::{router, AppState};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::json;
use uuid::Uuid;

const KID: &str = "test-key";

/// Serve `app` on a free loopback port and return its address.
async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = format!("http://{}", listener.local_addr().expect("address"));
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
    });
    address
}

fn b64(bytes: impl AsRef<[u8]>) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

struct Server {
    endpoint: String,
    hub_key: SigningKey,
    _dir: tempfile::TempDir,
}

impl Server {
    /// A library server with a Hub, holding three libraries of one track each: `ours` and `theirs`,
    /// linked to a Hub library, and `unlinked`, added but never linked.
    async fn start(ours: Uuid, theirs: Uuid) -> Self {
        let hub_key = SigningKey::from_bytes(&[7; 32]);
        let jwks = json!({ "keys": [{
            "kid": KID, "kty": "OKP", "crv": "Ed25519", "x": b64(hub_key.verifying_key().to_bytes()),
        }]});
        let hub = serve(axum::Router::new().route(
            "/.well-known/jwks.json",
            axum::routing::get(move || async move { axum::Json(jwks) }),
        ))
        .await;

        let dir = tempfile::tempdir().expect("tempdir");
        let state = AppState::new(&Config {
            backend_url: Some(hub),
            ..Config::embedded(dir.path().join("data"))
        })
        .await
        .expect("state");
        for (name, hub_id) in [
            ("ours", Some(ours)),
            ("theirs", Some(theirs)),
            ("unlinked", None),
        ] {
            add_library(&state, dir.path(), name, hub_id).await;
        }

        Self {
            endpoint: serve(router(state)).await,
            hub_key,
            _dir: dir,
        }
    }

    /// A stream token for `library`, signed by the Hub this server trusts.
    fn token(&self, library: Uuid) -> String {
        let header = json!({ "alg": "EdDSA", "typ": "JWT", "kid": KID });
        let claims = CapabilityClaims {
            sub: Uuid::now_v7(),
            aud: Uuid::nil(),
            library_id: library,
            resource: ResourceRef::Library {
                library_id: library,
            },
            action: CapabilityAction::StreamRead,
            permission_level: PermissionLevel::Read,
            room_id: None,
            jti: Uuid::now_v7(),
            iat: 0,
            exp: i64::MAX,
            kid: KID.into(),
        };
        let claims = serde_json::to_string(&claims).expect("claims");
        let signed = format!("{}.{}", b64(header.to_string()), b64(claims));
        let signature = self.hub_key.sign(signed.as_bytes()).to_bytes();
        format!("{signed}.{}", b64(signature))
    }

    async fn get(&self, path: &str, token: &str) -> reqwest::Response {
        reqwest::Client::new()
            .get(format!("{}{path}", self.endpoint))
            .bearer_auth(token)
            .send()
            .await
            .expect("request")
    }

    /// The names `GET /v1/libraries` gives this token.
    async fn listed(&self, token: &str) -> Vec<String> {
        let response = self.get("/v1/libraries", token).await;
        assert_eq!(response.status(), 200);
        let body: Vec<serde_json::Value> = response.json().await.expect("json");
        body.iter()
            .map(|l| l["name"].as_str().expect("name").to_string())
            .collect()
    }

    /// What the catalog and the stream answer this token for the library called `name`.
    async fn statuses(&self, name: &str, token: &str) -> Vec<u16> {
        let track = track_id(name);
        let mut statuses = Vec::new();
        for path in [
            format!("/v1/libraries/{name}/tracks"),
            format!("/v1/tracks/{track}"),
            format!("/v1/tracks/{track}/credits"),
            format!("/v1/stream/{track}"),
        ] {
            statuses.push(self.get(&path, token).await.status().as_u16());
        }
        statuses
    }
}

/// Each library's one track, under an id that follows from the library's name.
fn track_id(library: &str) -> Uuid {
    let mut bytes = [0; 16];
    bytes[..library.len()].copy_from_slice(library.as_bytes());
    Uuid::from_bytes(bytes)
}

/// A library called `name`, holding one track with a real file behind it.
async fn add_library(state: &AppState, dir: &Path, name: &str, hub_id: Option<Uuid>) {
    let file = dir.join(format!("{name}.flac"));
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src/testdata/tiny.flac"),
        &file,
    )
    .expect("fixture");
    let track = track_id(name).to_string();
    for statement in [
        "INSERT INTO libraries (id, name, path, hub_library_id) VALUES (?1, ?1, ?1, ?4)",
        "INSERT INTO files (content_hash, codec, sample_rate_hz, bit_depth, channels, lossless) \
         VALUES (?1, 'flac', 44100, 16, 2, 1)",
        "INSERT INTO file_paths (id, content_hash, library_id, path) VALUES (?1, ?1, ?1, ?3)",
        "INSERT INTO tracks (id, content_hash, title, title_norm) VALUES (?2, ?1, ?1, ?1)",
        "INSERT INTO library_tracks (library_id, track_id) VALUES (?1, ?2)",
    ] {
        sqlx::query(statement)
            .bind(name)
            .bind(&track)
            .bind(file.to_string_lossy())
            .bind(hub_id.map(|id| id.to_string()))
            .execute(&state.db)
            .await
            .expect(statement);
    }
}

#[tokio::test]
async fn a_token_opens_its_own_library_and_no_other() {
    let (ours, theirs) = (Uuid::now_v7(), Uuid::now_v7());
    let server = Server::start(ours, theirs).await;
    let token = server.token(ours);

    assert_eq!(server.listed(&token).await, ["ours"]);
    assert_eq!(server.statuses("ours", &token).await, [200; 4]);
    assert_eq!(server.statuses("theirs", &token).await, [403; 4]);
    // Added on the server but not linked: the Hub cannot have shared a library it does not know.
    assert_eq!(server.statuses("unlinked", &token).await, [403; 4]);
}

#[tokio::test]
async fn a_token_that_looks_like_the_local_session_opens_nothing() {
    // The desktop app's session carries a nil library id. A signed token with one is still a signed
    // token: only `CapToken::local` lifts the rule, and no claim can set that.
    let server = Server::start(Uuid::now_v7(), Uuid::now_v7()).await;
    let token = server.token(Uuid::nil());

    assert!(server.listed(&token).await.is_empty());
    for name in ["ours", "theirs", "unlinked"] {
        assert_eq!(server.statuses(name, &token).await, [403; 4], "{name}");
    }
}

#[tokio::test]
async fn a_token_nobody_signed_is_refused() {
    let ours = Uuid::now_v7();
    let mut server = Server::start(ours, Uuid::now_v7()).await;
    server.hub_key = SigningKey::from_bytes(&[8; 32]);
    let forged = server.token(ours);

    assert_eq!(server.get("/v1/libraries", &forged).await.status(), 401);
    assert_eq!(server.statuses("ours", &forged).await, [401; 4]);
}
