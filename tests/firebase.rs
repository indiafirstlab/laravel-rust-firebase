//! Tests with faked responses, for what the emulators don't cover: signatures, credentials, and
//! services without an emulator.

use std::io::Write;
use std::process::Command;
use std::sync::LazyLock;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use firebase::messaging::TokensUnregistered;
use firebase::{
    AppCheck, Auth, Fcm, Firebase, FirebaseConfig, FirebaseError, FirebaseServiceProvider, Message,
    Messaging, Project, ProjectConfig, RemoteConfig,
};
use laravel::event;
use laravel::foundation::ApplicationBuilder;
use laravel::http::client::{self, HttpFake, Request};
use laravel::notification::{self, Receives};
use laravel::testing::prelude::*;
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair, RsaPublicKeyComponents};
use serde_json::{Map, Value};

/// A service account's private key, made anew for each run so that none is in the repository.
static KEY: LazyLock<String> = LazyLock::new(|| {
    let output = Command::new("openssl")
        .args([
            "genpkey",
            "-algorithm",
            "RSA",
            "-pkeyopt",
            "rsa_keygen_bits:2048",
        ])
        .output()
        .expect("the tests need `openssl` to make a key");

    String::from_utf8(output.stdout).unwrap()
});

const ID_TOKEN_KEYS: &str = "www.googleapis.com/service_accounts/*";
const APP_CHECK_KEYS: &str = "firebaseappcheck.googleapis.com/v1/jwks";

fn credentials(project: &str) -> String {
    json!({
        "type": "service_account",
        "project_id": project,
        "client_email": format!("admin@{project}.iam.gserviceaccount.com"),
        "private_key": *KEY,
    })
    .to_string()
}

fn configure() -> ApplicationBuilder {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_env("FIREBASE_CREDENTIALS", credentials("acme"))
        .with_providers(|providers| {
            providers.add(FirebaseServiceProvider);
        })
}

fn create() -> Application {
    configure().create()
}

fn fake() -> HttpFake {
    client::fake()
        .with(
            "oauth2.googleapis.com/token",
            json!({ "access_token": "access", "expires_in": 3600 }),
        )
        .with(ID_TOKEN_KEYS, key_set())
        .with(APP_CHECK_KEYS, key_set())
}

fn key_pair() -> RsaKeyPair {
    let der: String = KEY.lines().filter(|line| !line.starts_with('-')).collect();

    RsaKeyPair::from_pkcs8(&STANDARD.decode(der).unwrap()).unwrap()
}

fn key_set() -> Value {
    let key = RsaPublicKeyComponents::<Vec<u8>>::from(key_pair().public());

    json!({ "keys": [{
        "kid": "one",
        "kty": "RSA",
        "n": URL_SAFE_NO_PAD.encode(key.n),
        "e": URL_SAFE_NO_PAD.encode(key.e),
    }] })
}

fn token(header: Value, claims: &Value) -> String {
    let encode = |value: &Value| URL_SAFE_NO_PAD.encode(value.to_string());
    let input = format!("{}.{}", encode(&header), encode(claims));
    let key = key_pair();
    let mut signature = vec![0; key.public().modulus_len()];
    key.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        input.as_bytes(),
        &mut signature,
    )
    .unwrap();

    format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature))
}

fn signed(claims: &Value) -> String {
    token(json!({ "alg": "RS256", "kid": "one" }), claims)
}

fn id_claims() -> Value {
    let now = laravel::now().timestamp().as_second();

    json!({
        "iss": "https://securetoken.google.com/acme",
        "aud": "acme",
        "sub": "user-1",
        "iat": now - 10,
        "auth_time": now - 10,
        "exp": now + 3600,
        "firebase": { "sign_in_provider": "password" },
    })
}

fn claims(token: &str) -> Value {
    let claims = token.split('.').nth(1).unwrap();

    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims).unwrap()).unwrap()
}

#[laravel::test(app = create)]
async fn id_tokens_are_verified(app: Application) {
    let http = fake().prevent_stray_requests();
    let auth = app.resolve::<Auth>().await;

    assert_eq!(
        auth.verify_id_token(&signed(&id_claims()))
            .await
            .unwrap()
            .uid,
        "user-1"
    );
    auth.verify_id_token(&signed(&id_claims())).await.unwrap();
    http.assert_sent_count(1);

    let changes = [
        ("iss", json!("https://securetoken.google.com/other")),
        ("iss", json!("https://session.firebase.google.com/acme")),
        ("aud", json!("other")),
        ("sub", json!("")),
        ("exp", json!(laravel::now().timestamp().as_second())),
        ("iat", json!(laravel::now().timestamp().as_second() + 600)),
        ("auth_time", Value::Null),
    ];

    for (name, value) in changes {
        let mut claims = id_claims();
        claims[name] = value;

        let error = auth.verify_id_token(&signed(&claims)).await.unwrap_err();
        assert!(
            matches!(error, FirebaseError::InvalidToken(_)),
            "{name}: {error}"
        );
    }
}

#[laravel::test(app = create)]
async fn forged_tokens_are_refused(app: Application) {
    let http = fake();
    let auth = app.resolve::<Auth>().await;

    let genuine = signed(&id_claims());
    let (_, signature) = genuine.rsplit_once('.').unwrap();
    let mut other = id_claims();
    other["sub"] = json!("admin");
    let swapped = signed(&other);
    let swapped = format!("{}.{signature}", swapped.rsplit_once('.').unwrap().0);

    let unsigned = token(json!({ "alg": "none", "kid": "one" }), &id_claims());
    let unsigned = format!("{}.", unsigned.rsplit_once('.').unwrap().0);

    let forged = [
        swapped,
        unsigned,
        token(json!({ "alg": "HS256", "kid": "one" }), &id_claims()),
        token(json!({ "alg": "RS256", "kid": "two" }), &id_claims()),
        token(json!({ "alg": "RS256" }), &id_claims()),
        "a.b".to_owned(),
        String::new(),
    ];

    for token in forged {
        let error = auth.verify_id_token(&token).await.unwrap_err();
        assert!(
            matches!(error, FirebaseError::InvalidToken(_)),
            "{token}: {error}"
        );
    }

    // Unknown keys don't cause a request each...
    http.assert_sent_count(1);
}

#[laravel::test(app = create)]
async fn revoked_tokens_are_refused(app: Application) {
    let valid_since = (laravel::now().timestamp().as_second()).to_string();
    let _http = fake().with(
        "identitytoolkit.googleapis.com/v1/projects/acme/accounts:lookup",
        json!({ "users": [{ "localId": "user-1", "validSince": valid_since }] }),
    );
    let auth = app.resolve::<Auth>().await;

    auth.verify_id_token(&signed(&id_claims())).await.unwrap();
    auth.verify_id_token_strict(&signed(&id_claims()))
        .await
        .unwrap_err();
}

#[laravel::test(app = create)]
async fn tenants_only_accept_their_own_tokens(app: Application) {
    let _http = fake();
    let auth = app.resolve::<Auth>().await.tenant("shop");
    let mut claims = id_claims();

    auth.verify_id_token(&signed(&claims)).await.unwrap_err();
    claims["firebase"]["tenant"] = json!("shop");
    auth.verify_id_token(&signed(&claims)).await.unwrap();
}

#[laravel::test(app = create)]
async fn custom_tokens_are_signed(app: Application) {
    let auth = app.resolve::<Auth>().await;
    let plan = Map::from_iter([("plan".to_owned(), json!("pro"))]);
    let token = auth.create_custom_token("user-1", plan).await.unwrap();

    let (input, signature) = token.rsplit_once('.').unwrap();
    RsaPublicKeyComponents::<Vec<u8>>::from(key_pair().public())
        .verify(
            &ring::signature::RSA_PKCS1_2048_8192_SHA256,
            input.as_bytes(),
            &URL_SAFE_NO_PAD.decode(signature).unwrap(),
        )
        .unwrap();
    assert_eq!(claims(&token)["uid"], "user-1");
    assert_eq!(claims(&token)["claims"]["plan"], "pro");

    let reserved = Map::from_iter([("aud".to_owned(), json!("x"))]);
    auth.create_custom_token("user-1", reserved)
        .await
        .unwrap_err();
}

#[laravel::test(app = create)]
async fn access_tokens_are_reused_until_they_expire(app: Application) {
    let http = fake();
    let firebase = app.resolve::<Firebase>().await;

    firebase.access_token().await.unwrap();
    firebase.access_token().await.unwrap();
    http.assert_sent_count(1);

    app.travel(1.hour());
    firebase.access_token().await.unwrap();
    http.assert_sent_count(2);
}

#[laravel::test]
async fn private_keys_may_have_escaped_newlines() {
    let mut credentials: Value = serde_json::from_str(&credentials("acme")).unwrap();
    credentials["private_key"] = json!(KEY.replace('\n', "\\n"));

    let app = configure()
        .with_env("FIREBASE_CREDENTIALS", credentials.to_string())
        .create();
    let auth = app.resolve::<Auth>().await;

    app.scope(async || auth.create_custom_token("user-1", Map::new()).await)
        .await
        .unwrap();
}

/// A test application without `FIREBASE_CREDENTIALS`.
fn without_credentials() -> ApplicationBuilder {
    configure().with_env("FIREBASE_CREDENTIALS", "")
}

#[laravel::test]
async fn keys_may_be_separate_variables() {
    let app = without_credentials()
        .with_envs([
            ("FIREBASE_PROJECT_ID", "acme"),
            (
                "FIREBASE_CLIENT_EMAIL",
                "admin@acme.iam.gserviceaccount.com",
            ),
            ("FIREBASE_PRIVATE_KEY", &*KEY),
        ])
        .create();
    let firebase = app.resolve::<Firebase>().await;
    assert!(firebase.is_configured());

    let token = app
        .scope(async || {
            firebase
                .auth()
                .create_custom_token("user-1", Map::new())
                .await
        })
        .await
        .unwrap();
    assert_eq!(claims(&token)["iss"], "admin@acme.iam.gserviceaccount.com");
}

#[test]
#[should_panic(expected = "`FIREBASE_PRIVATE_KEY` is required")]
fn half_of_the_keys_is_a_mistake() {
    without_credentials()
        .with_env(
            "FIREBASE_CLIENT_EMAIL",
            "admin@acme.iam.gserviceaccount.com",
        )
        .create();
}

#[laravel::test]
async fn json_may_have_unescaped_newlines() {
    let app = configure()
        .with_env(
            "FIREBASE_CREDENTIALS",
            credentials("acme").replace("\\n", "\n"),
        )
        .create();

    assert_eq!(app.resolve::<Firebase>().await.id().await.unwrap(), "acme");
}

#[laravel::test(app = create)]
async fn keys_may_come_from_the_application(app: Application) {
    let _ = &app;
    let http = fake().with("fcm.googleapis.com/*", fcm);
    let email = "admin@shop.iam.gserviceaccount.com";

    let project = Project::connect(ProjectConfig::service_account("shop", email, &KEY));
    project
        .messaging()
        .send(&Message::to_token("here"))
        .await
        .unwrap();

    http.assert_sent(|request| request.url().contains("/projects/shop/messages:send"));
    assert!(project.is_configured());
    assert!(!Project::connect(ProjectConfig::default()).is_configured());
}

#[laravel::test]
async fn firebase_is_configured_with_credentials() {
    let app = configure().create();
    assert!(app.resolve::<Firebase>().await.is_configured());

    let app = configure().with_env("FIREBASE_CREDENTIALS", " ").create();
    assert!(!app.resolve::<Firebase>().await.is_configured());
}

/// An error as Cloud Messaging answers it.
fn refusal(status: u16, code: &str) -> client::FakeResponse {
    client::response().status(status).json(json!({ "error": {
        "code": status,
        "message": "It can't be sent.",
        "details": [{ "errorCode": code }],
    } }))
}

/// Whether Laravel's queue would fail a delivery with this error at once, rather than retry it. It
/// looks for a client error that holds a 4xx response.
fn is_final(error: &laravel::Error) -> bool {
    error.chain().any(|source| {
        source
            .downcast_ref::<client::Error>()
            .and_then(client::Error::response)
            .is_some_and(|response| response.client_error() && response.status() != 429)
    })
}

async fn push_to(tokens: &[&str]) -> laravel::Result<()> {
    let tokens = tokens.iter().map(|token| (*token).to_owned()).collect();

    notification::to(&Customer(tokens)).send(OrderShipped).await
}

#[laravel::test(app = create)]
async fn pushes_are_only_retried_when_that_can_help(app: Application) {
    let _ = &app;
    let _http = fake().with("fcm.googleapis.com/*", fcm);

    assert!(is_final(&push_to(&["invalid"]).await.unwrap_err()));
    assert!(!is_final(&push_to(&["busy"]).await.unwrap_err()));
    assert!(!is_final(&push_to(&["limited"]).await.unwrap_err()));

    // One device may still get it, so it's worth another try...
    assert!(!is_final(&push_to(&["invalid", "busy"]).await.unwrap_err()));

    // Trying again would notify the first device twice...
    push_to(&["here", "busy"]).await.unwrap();
    push_to(&["gone"]).await.unwrap();
}

#[laravel::test(app = create)]
async fn another_projects_credentials_dont_unregister_devices(app: Application) {
    let _ = &app;
    let _http = fake().with("fcm.googleapis.com/*", fcm);
    let events = event::fake();

    // The mistake has to show up, rather than pass for a delivery...
    assert!(is_final(
        &push_to(&["foreign", "foreign"]).await.unwrap_err()
    ));
    events.assert_not_dispatched::<TokensUnregistered>();
}

#[laravel::test]
async fn a_failing_listener_doesnt_push_again() {
    let app = configure()
        .with_events(|events, _| {
            events.listen(
                async |_: event::Event<TokensUnregistered>| -> laravel::Result<()> {
                    Err(laravel::abort_with(500, "the database is down"))
                },
            );
        })
        .create();

    app.scope(async || {
        let _http = fake().with("fcm.googleapis.com/*", fcm);

        push_to(&["here", "gone"]).await
    })
    .await
    .unwrap();
}

fn fcm(request: &Request) -> client::FakeResponse {
    match request.data()["message"]["token"].as_str() {
        Some("gone") => refusal(404, "UNREGISTERED"),
        Some("foreign") => refusal(403, "SENDER_ID_MISMATCH"),
        Some("invalid") => refusal(400, "INVALID_ARGUMENT"),
        Some("limited") => refusal(429, "QUOTA_EXCEEDED"),
        Some("busy") => refusal(503, "UNAVAILABLE"),
        _ => client::response().json(json!({ "name": "projects/acme/messages/1" })),
    }
}

#[laravel::test(app = create)]
async fn messages_are_sent_to_each_token(app: Application) {
    let http = fake().with("fcm.googleapis.com/v1/projects/acme/messages:send", fcm);
    let messaging = app.resolve::<Messaging>().await;
    let message = Message::new().notification("Hi", "There").data("id", "42");

    let report = messaging
        .send_to_tokens(&message, &["here", "gone", "foreign", "invalid"])
        .await;
    assert_eq!((report.success_count(), report.failure_count()), (1, 3));
    assert_eq!(report.unregistered_tokens(), ["gone"]);

    http.assert_sent(|request| {
        request.has_header("authorization", "Bearer access")
            && request.data()["message"]
                == json!({
                    "token": "here",
                    "notification": { "title": "Hi", "body": "There" },
                    "data": { "id": "42" },
                })
    });

    messaging.send(&message).await.unwrap_err();
}

#[laravel::test]
async fn messages_survive_the_queue() {
    for message in [
        Message::new().data("a", "b"),
        Message::to_topic("news").notification("a", "b"),
    ] {
        let queued = serde_json::to_string(&message).unwrap();

        assert_eq!(serde_json::from_str::<Message>(&queued).unwrap(), message);
    }
}

struct Customer(Vec<String>);

impl Receives<Fcm> for Customer {
    fn route(&self) -> Option<Vec<String>> {
        Some(self.0.clone())
    }
}

#[derive(Clone)]
struct OrderShipped;

#[laravel::notification]
impl OrderShipped {
    #[via(Fcm)]
    fn push(&self, _customer: &Customer) -> Message {
        Message::new().notification("Order shipped", "It arrives on Friday.")
    }
}

#[laravel::test(app = create)]
async fn notifications_are_pushed(app: Application) -> laravel::Result<()> {
    let http = fake().with("fcm.googleapis.com/*", fcm);
    let events = event::fake();
    let _ = &app;

    push_to(&["here", "gone"]).await?;

    http.assert_sent(|request| request.data()["message"]["token"] == "here");
    events.assert_dispatched_where::<TokensUnregistered>(|event| event.tokens == ["gone"]);

    Ok(())
}

#[laravel::test(app = create)]
async fn remote_config_is_published_with_its_etag(app: Application) {
    let body = json!({
        "parameters": { "color": { "defaultValue": { "useInAppDefault": true }, "valueType": "STRING" } },
        "version": { "versionNumber": "7" },
    });
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gzip.write_all(body.to_string().as_bytes()).unwrap();

    let http = fake().with(
        "firebaseremoteconfig.googleapis.com/*",
        client::response()
            .header("content-encoding", "gzip")
            .header("etag", "etag-7")
            .body(gzip.finish().unwrap()),
    );
    let remote_config = app.resolve::<RemoteConfig>().await;

    let mut template = remote_config.get().await.unwrap();
    template.set("size", "large");
    remote_config.publish(&template).await.unwrap();

    http.assert_sent(|request| {
        let parameters = &request.data()["parameters"];

        request.has_header("if-match", "etag-7")
            && parameters["size"]["defaultValue"]["value"] == "large"
            && parameters["color"] == body["parameters"]["color"]
    });
}

#[laravel::test(app = create)]
async fn app_check_tokens_are_verified_and_consumed(app: Application) {
    let _http = fake().with(
        "firebaseappcheck.googleapis.com/v1beta/projects/acme:verifyAppCheckToken",
        client::sequence()
            .push(json!({}))
            .push(json!({ "alreadyConsumed": true })),
    );
    let app_check = app.resolve::<AppCheck>().await;
    let mut claims = json!({
        "iss": "https://firebaseappcheck.googleapis.com/123",
        "aud": ["projects/123", "projects/acme"],
        "sub": "1:123:android:abc",
        "exp": laravel::now().timestamp().as_second() + 60,
    });

    let token = signed(&claims);
    assert_eq!(
        app_check.consume_token(&token).await.unwrap().app_id,
        "1:123:android:abc"
    );
    app_check.consume_token(&token).await.unwrap_err();

    claims["aud"] = json!(["projects/other"]);
    app_check.verify_token(&signed(&claims)).await.unwrap_err();
}

#[laravel::test]
async fn an_empty_name_never_reaches_what_holds_it() {
    let app = configure()
        .with_envs([
            ("FIREBASE_DATABASE_URL", "https://acme.firebaseio.com"),
            ("FIREBASE_STORAGE_DEFAULT_BUCKET", "files"),
        ])
        .create();
    let firebase = app.resolve::<Firebase>().await;

    app.scope(async || {
        let http = fake();

        let bucket = firebase.storage().default_bucket().unwrap();
        let mut reached = Vec::new();
        let mut check = |name: &'static str, refused: bool| {
            if !refused {
                reached.push(name);
            }
        };
        check(
            "signed_url",
            bucket.signed_url("", 5.minutes()).await.is_err(),
        );
        check(
            "upload",
            bucket.upload("", "x", "text/plain").await.is_err(),
        );
        check("download", bucket.download("").await.is_err());
        check("delete", bucket.delete("").await.is_err());

        let database = firebase.database();
        let users = database.reference("users");
        check("child", users.child("").remove().await.is_err());
        check(
            "reference",
            database.reference("users/").remove().await.is_err(),
        );
        check(
            "root child",
            database.reference("").child("").remove().await.is_err(),
        );
        check(
            "root slash",
            database.reference("/").remove().await.is_err(),
        );

        let firestore = firebase.firestore();
        let users = firestore.collection("users");
        check("document", users.document("").delete().await.is_err());
        check("collection", firestore.collection("").get().await.is_err());
        check("group", firestore.collection_group("").get().await.is_err());
        check(
            "nested",
            firestore.collection("users//posts").get().await.is_err(),
        );
        check(
            "below",
            users.document("1").collection("").get().await.is_err(),
        );

        assert_eq!(reached, Vec::<&str>::new());
        http.assert_nothing_sent();
    })
    .await;
}

#[laravel::test]
async fn projects_have_their_own_credentials() {
    let app = configure()
        .with_config(|config, _| {
            config.section_mut::<FirebaseConfig>().add_project(
                "admin",
                ProjectConfig {
                    credentials: Some(credentials("other")),
                    ..Default::default()
                },
            );
        })
        .create();
    let firebase = app.resolve::<Firebase>().await;

    assert_eq!(firebase.id().await.unwrap(), "acme");
    assert_eq!(
        firebase.project("admin").unwrap().id().await.unwrap(),
        "other"
    );
    assert!(firebase.project("missing").is_err());
}

#[laravel::test]
async fn unreadable_credentials_keep_their_secrets() {
    let app = configure()
        .with_env(
            "FIREBASE_CREDENTIALS",
            r#"{"type":"service_account","private_key":"hunter2"}"#,
        )
        .create();
    let error = app
        .resolve::<Firebase>()
        .await
        .access_token()
        .await
        .unwrap_err();

    assert!(matches!(error, FirebaseError::NotConfigured(_)));
    assert!(!format!("{error:?}").contains("hunter2"));
}

#[laravel::test]
async fn the_auth_emulator_is_refused_in_production() {
    let production = || configure().with_env("APP_ENV", "production");

    production().create().boot().await.unwrap();

    let error = production()
        .with_env("FIREBASE_AUTH_EMULATOR_HOST", "127.0.0.1:9099")
        .create()
        .boot()
        .await
        .unwrap_err();
    assert!(error.to_string().contains("FIREBASE_AUTH_EMULATOR_HOST"));
}

#[laravel::test(app = create)]
async fn the_check_command_reports_the_project(app: Application) {
    let _http = fake();

    app.command("firebase:check").await.assert_successful();
}
