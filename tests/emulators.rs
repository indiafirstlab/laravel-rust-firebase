//! Tests against the Firebase emulators:
//!
//! ```shell
//! firebase emulators:exec --project demo-laravel --config tests/emulators/firebase.json \
//!     "cargo test --test emulators -- --ignored"
//! ```

use std::collections::BTreeMap;

use firebase::auth::{CreateUser, EmailLink, UpdateUser, UserQuery};
use firebase::firestore::{self, Direction, Operator};
use firebase::{Firebase, FirebaseServiceProvider};
use laravel::testing::prelude::*;
use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("FIREBASE_PROJECT_ID", "demo-laravel"),
            (
                "FIREBASE_DATABASE_URL",
                "https://demo-laravel-default-rtdb.firebaseio.com",
            ),
            (
                "FIREBASE_STORAGE_DEFAULT_BUCKET",
                "demo-laravel.appspot.com",
            ),
            ("FIREBASE_AUTH_EMULATOR_HOST", "127.0.0.1:9399"),
            ("FIRESTORE_EMULATOR_HOST", "127.0.0.1:8390"),
            ("FIREBASE_DATABASE_EMULATOR_HOST", "127.0.0.1:9300"),
            ("FIREBASE_STORAGE_EMULATOR_HOST", "127.0.0.1:9499"),
        ])
        .with_providers(|providers| {
            providers.add(FirebaseServiceProvider);
        })
        .create()
}

#[laravel::test(app = create)]
#[ignore = "needs the Firebase emulators"]
async fn users_and_tokens(app: Application) -> laravel::Result<()> {
    let auth = app.resolve::<Firebase>().await.auth();

    if let Some(user) = auth.get_user_by_email("asha@example.com").await? {
        auth.delete_user(&user.uid).await?;
    }

    let user = auth
        .create_user(
            CreateUser::new()
                .email("asha@example.com")
                .password("secret-1")
                .display_name("Asha")
                .disabled(false),
        )
        .await?;
    assert_eq!(user.display_name.as_deref(), Some("Asha"));
    assert!(user.created_at.is_some());
    assert_eq!(user.providers[0].provider_id, "password");

    auth.set_custom_claims(&user.uid, Map::from_iter([("admin".into(), json!(true))]))
        .await?;

    let signed_in = auth
        .sign_in_with_password("asha@example.com", "secret-1")
        .await?;
    let token = auth.verify_id_token_strict(&signed_in.id_token).await?;
    assert_eq!(token.uid, user.uid);
    assert_eq!(token.claim("admin"), Some(&json!(true)));
    assert_eq!(token.sign_in_provider(), Some("password"));

    let refreshed = auth
        .sign_in_with_refresh_token(&signed_in.refresh_token)
        .await?;
    assert_eq!(
        auth.verify_id_token(&refreshed.id_token).await?.uid,
        user.uid
    );

    let cookie = auth
        .create_session_cookie(&signed_in.id_token, 5.days())
        .await?;
    assert_eq!(
        auth.verify_session_cookie_strict(&cookie).await?.uid,
        user.uid
    );
    assert!(auth.verify_id_token(&cookie).await.is_err());

    let custom = auth
        .create_custom_token(&user.uid, Map::from_iter([("plan".into(), json!("pro"))]))
        .await?;
    let signed_in = auth.sign_in_with_custom_token(&custom).await?;
    let token = auth.verify_id_token(&signed_in.id_token).await?;
    assert_eq!(token.claim("plan"), Some(&json!("pro")));

    let link = auth
        .email_link(EmailLink::PasswordReset, "asha@example.com", None)
        .await?;
    let code = link
        .split("oobCode=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap();
    assert_eq!(
        auth.verify_password_reset_code(code).await?,
        "asha@example.com"
    );
    auth.confirm_password_reset(code, "secret-2").await?;
    auth.sign_in_with_password("asha@example.com", "secret-2")
        .await?;

    let error = auth
        .create_user(
            CreateUser::new()
                .email("asha@example.com")
                .password("secret-1"),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some("EMAIL_EXISTS"));

    let changed = auth
        .update_user(
            &user.uid,
            UpdateUser::new().remove_display_name().disabled(true),
        )
        .await?;
    assert_eq!(changed.display_name, None);
    assert!(changed.disabled);
    assert!(
        auth.verify_id_token_strict(&signed_in.id_token)
            .await
            .is_err()
    );

    assert!(
        auth.list_users(10, None)
            .await?
            .users
            .iter()
            .any(|found| found.uid == user.uid)
    );
    assert!(!auth.query_users(&UserQuery::new()).await?.is_empty());
    assert_eq!(
        auth.get_users(&[user.uid.as_str(), "nobody"]).await?.len(),
        1
    );

    assert!(
        auth.delete_users(&[&user.uid], true)
            .await?
            .errors
            .is_empty()
    );
    assert!(auth.get_user(&user.uid).await?.is_none());

    Ok(())
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct City {
    name: String,
    population: i64,
    area: f64,
    tags: Vec<String>,
    #[serde(with = "firestore::as_timestamp")]
    founded_at: Option<Timestamp>,
}

fn city(name: &str, population: i64) -> City {
    City {
        name: name.to_owned(),
        population,
        area: 1.5,
        tags: vec!["india".to_owned()],
        founded_at: Some("2001-02-03T04:05:06Z".parse().unwrap()),
    }
}

#[laravel::test(app = create)]
#[ignore = "needs the Firebase emulators"]
async fn firestore_documents_and_queries(app: Application) -> laravel::Result<()> {
    let firestore = app.resolve::<Firebase>().await.firestore();
    let cities = firestore.collection("cities");

    for document in cities.get().await? {
        firestore.document(&document.path).delete().await?;
    }

    let pune = cities.document("pune");
    assert!(pune.get().await?.is_none());
    assert!(
        pune.update(json!({ "name": "Pune" }))
            .await
            .unwrap_err()
            .is_not_found()
    );

    pune.set(city("Pune", 7)).await?;
    assert_eq!(pune.get().await?.unwrap().data::<City>()?, city("Pune", 7));

    // Firestore must hold a real timestamp, or range filters wouldn't match it...
    let before: Timestamp = "2020-01-01T00:00:00Z".parse().unwrap();
    let old = cities.filter(
        "founded_at",
        Operator::LessThan,
        firestore::timestamp(before),
    );
    assert_eq!(old.count().await?, 1);

    pune.merge(json!({ "address": { "state": "MH", "pin": 411001 } }))
        .await?;
    pune.merge(
        json!({ "address": { "state": "Maharashtra" }, "seen": firestore::server_timestamp() }),
    )
    .await?;
    pune.update(json!({
        "address.first-line": "Shaniwar Wada",
        "population": firestore::increment(3),
        "tags": firestore::array_union(["india", "fort"]),
        "area": firestore::delete_field(),
    }))
    .await?;

    let document = pune.get().await?.unwrap();
    let fields = document.fields();
    assert_eq!(fields["population"], 10);
    assert_eq!(fields["tags"], json!(["india", "fort"]));
    assert_eq!(fields["address"]["state"], "Maharashtra");
    assert_eq!(fields["address"]["pin"], 411001);
    assert!(!fields.contains_key("area"));
    assert!(fields["seen"].is_string());

    // A field whose name has a dot, or needs quoting, is one key of the map above...
    assert_eq!(fields["address"]["first-line"], "Shaniwar Wada");

    pune.merge(json!({ "mayor": null })).await?;
    let without_mayor = cities.filter("mayor", Operator::Equal, None::<String>);
    assert_eq!(without_mayor.count().await?, 1);
    let named = cities.filter("name", Operator::NotEqual, None::<String>);
    assert_eq!(named.count().await?, 1);
    assert!(cities.query().start_after(5).get().await.is_err());

    let added = cities.add(city("Surat", 5)).await?;
    added
        .collection("wards")
        .add(json!({ "city": pune.to_value().await? }))
        .await?;
    let wards = firestore.collection_group("wards").get().await?;
    assert_eq!(wards.last().unwrap().fields()["city"], "cities/pune");
    assert_eq!(added.collection("wards").get().await?.len(), 1);

    let found = cities
        .filter("population", Operator::GreaterThanOrEqual, 5)
        .filter("population", Operator::LessThan, 100)
        .order_by("population", Direction::Descending)
        .get()
        .await?;
    let names: Vec<_> = found
        .iter()
        .map(|city| city.fields()["name"].clone())
        .collect();
    assert_eq!(names, ["Pune", "Surat"]);

    let after = cities
        .query()
        .order_by("population", Direction::Ascending)
        .start_after([5]);
    assert_eq!(after.first().await?.unwrap().id(), "pune");

    firestore
        .batch()
        .set(&cities.document("a"), json!({ "population": 1 }))?
        .delete(&added)?
        .commit()
        .await?;
    assert!(added.get().await?.is_none());

    Ok(())
}

#[laravel::test(app = create)]
#[ignore = "needs the Firebase emulators"]
async fn firestore_transactions_retry(app: Application) -> laravel::Result<()> {
    let firestore = app.resolve::<Firebase>().await.firestore();
    let counter = firestore.document("counters/visits");
    counter.set(json!({ "count": 0 })).await?;

    let add = async || {
        firestore
            .transaction(async |transaction| {
                let count = transaction.get(&counter).await?.unwrap().fields()["count"].as_i64();
                transaction.update(&counter, json!({ "count": count.unwrap() + 1 }))?;

                Ok(())
            })
            .await
    };
    laravel::task::try_join!(add(), add(), add())?;

    assert_eq!(counter.get().await?.unwrap().fields()["count"], 3);

    let failed: laravel::Result<()> = firestore
        .transaction(async |transaction| {
            transaction.delete(&counter)?;

            Err(laravel::abort_with(422, "no"))
        })
        .await;
    assert!(failed.is_err());
    assert!(counter.get().await?.is_some());

    Ok(())
}

#[laravel::test(app = create)]
#[ignore = "needs the Firebase emulators"]
async fn realtime_database(app: Application) -> laravel::Result<()> {
    let database = app.resolve::<Firebase>().await.database();
    let people = database.reference("people");
    people.remove().await?;
    assert_eq!(people.get::<Value>().await?, None);

    people
        .child("asha")
        .set(json!({ "age": 30, "name": "Asha" }))
        .await?;
    let pushed = people.push(json!({ "age": 20 })).await?;
    pushed.update(json!({ "name": "Ravi" })).await?;
    assert_eq!(
        pushed.get::<Value>().await?,
        Some(json!({ "age": 20, "name": "Ravi" }))
    );

    let mut keys = people.child_keys().await?;
    keys.sort();
    let mut expected = vec!["asha", pushed.key()];
    expected.sort();
    assert_eq!(keys, expected);

    let adults: BTreeMap<String, Value> = people
        .clone()
        .order_by_child("age")
        .start_at(25)
        .get()
        .await?
        .unwrap();
    assert_eq!(adults.keys().collect::<Vec<_>>(), ["asha"]);

    let likes = database.reference("likes");
    likes.remove().await?;
    let like = || likes.transaction(|likes: Option<u64>| likes.unwrap_or(0) + 1);
    laravel::task::try_join!(like(), like(), like())?;
    assert_eq!(likes.get::<u64>().await?, Some(3));

    let rules = database.rules().await?;
    assert_eq!(rules["rules"][".read"], false);

    Ok(())
}

#[laravel::test(app = create)]
#[ignore = "needs the Firebase emulators"]
async fn storage_files(app: Application) -> laravel::Result<()> {
    let bucket = app.resolve::<Firebase>().await.storage().default_bucket()?;
    let name = "notes/hello world.txt";

    let object = bucket.upload(name, "Hello!", "text/plain").await?;
    assert_eq!(object.name, name);
    assert_eq!(bucket.download(name).await?, b"Hello!");
    assert_eq!(bucket.get(name).await?.unwrap().size.as_deref(), Some("6"));
    assert_eq!(bucket.list("notes/", None).await?.items.len(), 1);

    bucket
        .upload_file("notes/cargo.toml", "Cargo.toml", "text/plain")
        .await?;
    assert!(
        bucket
            .download("notes/cargo.toml")
            .await?
            .starts_with(b"[package]")
    );
    bucket.delete("notes/cargo.toml").await?;

    bucket.delete(name).await?;
    assert!(bucket.get(name).await?.is_none());

    Ok(())
}
