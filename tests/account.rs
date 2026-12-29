//! The account and rating API: session validation against the website,
//! ratings, account deletion, CORS and the write guard.

mod common;

use std::time::Duration;

use common::*;
use intelicraft_marketplace::config::Quota;
use reqwest::Method;
use serde_json::{Value, json};
use wiremock::{
    Mock, ResponseTemplate,
    matchers::{method, path},
};

const RATING: &str = "/v1/plugins/hello/rating";

/// A server with the plugin `hello` published.
async fn start() -> Harness {
    let harness = Harness::start().await;
    harness.seed_plugin("hello", "octo/hello", 1).await;
    harness.seed_version("hello", "1.0.0").await;
    harness
}

/// Every answer of the website's `/api/session` from now on.
async fn website_answers(harness: &Harness, response: ResponseTemplate) {
    harness.website.reset().await;
    Mock::given(method("GET"))
        .and(path("/api/session"))
        .respond_with(response)
        .mount(&harness.website)
        .await;
}

async fn rate(harness: &Harness, cookie: &str, stars: u8) -> reqwest::Response {
    harness
        .website_request(Method::PUT, RATING, cookie)
        .json(&json!({"stars": stars}))
        .send()
        .await
        .unwrap()
}

async fn me(harness: &Harness, cookie: &str) -> reqwest::Response {
    harness
        .http
        .get(harness.at("/v1/me"))
        .header("cookie", format!("{SESSION_COOKIE}={cookie}"))
        .send()
        .await
        .unwrap()
}

async fn rating_of(harness: &Harness) -> Value {
    harness
        .index_plugin("hello")
        .await
        .unwrap()
        .get("rating")
        .cloned()
        .filter(|rating| rating["count"] != 0)
        .unwrap_or(Value::Null)
}

#[tokio::test]
async fn me_is_the_profile_and_the_ratings() {
    let harness = start().await;
    harness.sign_in("abc", profile("583231", "octocat")).await;
    assert_eq!(rate(&harness, "abc", 5).await.status(), 204);

    let response = me(&harness, "abc").await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({
            "id": "583231",
            "login": "octocat",
            "name": "The Octocat",
            "avatar_url": "https://avatars.githubusercontent.com/u/583231",
            "created_at": "2011-01-25T18:44:36Z",
            "ratings": {"hello": 5},
        })
    );
}

#[tokio::test]
async fn only_the_session_cookie_and_the_secret_reach_the_website() {
    let harness = start().await;
    harness.sign_in("abc", profile("583231", "octocat")).await;

    // A client that sends everything it can think of to pass as user 1.
    let response = harness
        .http
        .put(harness.at(RATING))
        .header("origin", WEBSITE_ORIGIN)
        .header("content-type", "application/json")
        .header(
            "cookie",
            format!("theme=dark; {SESSION_COOKIE}=abc; other_session=zzz"),
        )
        .header("authorization", "Bearer client-supplied")
        .header("x-user-id", "1")
        .header("x-github-user-id", "1")
        .header("x-forwarded-user", "admin")
        .json(&json!({"stars": 4, "id": "1", "user": {"id": "1"}, "login": "admin"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);

    let requests = harness.website.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method.as_str(), "GET");
    assert_eq!(request.url.path(), "/api/session");
    assert_eq!(request.url.query(), None);
    assert!(request.body.is_empty());
    let cookies: Vec<_> = request.headers.get_all("cookie").iter().collect();
    assert_eq!(cookies, [format!("{SESSION_COOKIE}=abc").as_str()]);
    assert_eq!(
        request.headers["authorization"],
        format!("Bearer {SESSION_SECRET}").as_str()
    );
    for header in [
        "x-user-id",
        "x-github-user-id",
        "x-forwarded-user",
        "origin",
    ] {
        assert!(
            !request.headers.contains_key(header),
            "{header} was forwarded"
        );
    }

    // The rating belongs to the user the website named, not to user 1.
    let users: Vec<(String,)> = sqlx::query_as("SELECT github_user_id FROM ratings")
        .fetch_all(&harness.state.db)
        .await
        .unwrap();
    assert_eq!(users, [("583231".to_owned(),)]);
}

#[tokio::test]
async fn identity_is_never_taken_from_the_client() {
    let harness = start().await;
    // The website knows no session at all.
    website_answers(&harness, ResponseTemplate::new(401)).await;

    // No cookie: refused without asking the website.
    let response = harness
        .http
        .put(harness.at(RATING))
        .header("origin", WEBSITE_ORIGIN)
        .header("content-type", "application/json")
        .header("x-user-id", "583231")
        .json(&json!({"stars": 5, "id": "583231"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    assert_eq!(error_code(response).await, "no_session");
    assert!(
        harness
            .website
            .received_requests()
            .await
            .unwrap()
            .is_empty()
    );

    // Another cookie name does not count as a session either.
    let response = harness
        .http
        .get(harness.at("/v1/me"))
        .header("cookie", "intelicraft_session=abc; session=abc")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    assert!(
        harness
            .website
            .received_requests()
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(rating_of(&harness).await, Value::Null);
}

#[tokio::test]
async fn a_session_is_checked_on_every_request_and_ends_with_logout() {
    let harness = start().await;
    harness.sign_in("abc", profile("583231", "octocat")).await;

    assert_eq!(me(&harness, "abc").await.status(), 200);
    assert_eq!(me(&harness, "abc").await.status(), 200);
    // Nothing is cached: two requests, two questions to the website.
    assert_eq!(requests_to(&harness.website, "/api/session").await, 2);
    assert_eq!(rate(&harness, "abc", 5).await.status(), 204);

    // The user signs out on the website; it answers 401, with no body.
    website_answers(&harness, ResponseTemplate::new(401)).await;
    let response = me(&harness, "abc").await;
    assert_eq!(response.status(), 401);
    assert_eq!(error_code(response).await, "no_session");
    let response = rate(&harness, "abc", 1).await;
    assert_eq!(response.status(), 401);
    let response = harness
        .website_request(Method::DELETE, "/v1/me", "abc")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    // The rating from before the logout stands.
    assert_eq!(
        rating_of(&harness).await,
        json!({"average": 5.0, "count": 1})
    );

    // A 401 with the documented body means the same.
    website_answers(
        &harness,
        ResponseTemplate::new(401).set_body_json(json!({"error": "no_session"})),
    )
    .await;
    assert_eq!(me(&harness, "abc").await.status(), 401);
}

#[tokio::test]
async fn a_website_that_cannot_vouch_is_unavailable() {
    let harness = start().await;
    let unavailable = async |what: &str| {
        for response in [me(&harness, "abc").await, rate(&harness, "abc", 5).await] {
            assert_eq!(response.status(), 503, "{what}");
            assert_eq!(error_code(response).await, "accounts_unavailable", "{what}");
        }
    };

    website_answers(&harness, ResponseTemplate::new(500)).await;
    unavailable("a 500").await;

    website_answers(
        &harness,
        ResponseTemplate::new(502).set_body_string("Bad Gateway"),
    )
    .await;
    unavailable("a 502").await;

    // The website refuses the service secret.
    website_answers(&harness, ResponseTemplate::new(403)).await;
    unavailable("a 403").await;
    website_answers(
        &harness,
        ResponseTemplate::new(403).set_body_json(json!({"error": "invalid_service_credentials"})),
    )
    .await;
    unavailable("a 403 with a body").await;

    website_answers(
        &harness,
        ResponseTemplate::new(200).set_body_string("<html>"),
    )
    .await;
    unavailable("a body that is not JSON").await;

    website_answers(
        &harness,
        ResponseTemplate::new(200).set_body_json(json!({"login": "octocat"})),
    )
    .await;
    unavailable("a profile without an id").await;

    let mut numeric_id = profile("583231", "octocat");
    numeric_id["id"] = json!(583231);
    website_answers(
        &harness,
        ResponseTemplate::new(200).set_body_json(numeric_id),
    )
    .await;
    unavailable("an id that is not a string").await;

    let mut no_date = profile("583231", "octocat");
    no_date["created_at"] = json!("a while ago");
    website_answers(&harness, ResponseTemplate::new(200).set_body_json(no_date)).await;
    unavailable("a creation time that is not a timestamp").await;

    website_answers(&harness, ResponseTemplate::new(404)).await;
    unavailable("a 404").await;

    assert_eq!(rating_of(&harness).await, Value::Null);
    // The public side is untouched by the website's trouble.
    let index = harness
        .http
        .get(harness.at("/v1/index.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(index.status(), 200);
}

#[tokio::test]
async fn a_website_that_is_down_or_slow_is_unavailable() {
    // Nothing listens where the website should be.
    let harness = Harness::start_with(|config| {
        config.website_api_url = "http://127.0.0.1:9".into();
    })
    .await;
    assert_eq!(me(&harness, "abc").await.status(), 503);

    // The website takes longer than the three seconds it gets.
    let harness = start().await;
    website_answers(
        &harness,
        ResponseTemplate::new(200)
            .set_body_json(profile("583231", "octocat"))
            .set_delay(Duration::from_secs(5)),
    )
    .await;
    let started = std::time::Instant::now();
    let response = me(&harness, "abc").await;
    assert_eq!(response.status(), 503);
    assert_eq!(error_code(response).await, "accounts_unavailable");
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_secs(2) && waited < Duration::from_millis(4500),
        "{waited:?}"
    );
}

#[tokio::test]
async fn a_redirect_from_the_website_is_not_followed() {
    let harness = start().await;
    harness.website.reset().await;
    // Following the redirect would find a perfectly good profile.
    Mock::given(method("GET"))
        .and(path("/api/session"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/elsewhere"))
        .mount(&harness.website)
        .await;
    Mock::given(method("GET"))
        .and(path("/elsewhere"))
        .respond_with(ResponseTemplate::new(200).set_body_json(profile("583231", "octocat")))
        .mount(&harness.website)
        .await;

    let response = me(&harness, "abc").await;
    assert_eq!(response.status(), 503);
    assert_eq!(requests_to(&harness.website, "/elsewhere").await, 0);
    assert_eq!(requests_to(&harness.website, "/api/session").await, 1);
}

#[tokio::test]
async fn ratings_are_set_changed_and_removed() {
    let harness = start().await;
    harness.sign_in("abc", profile("583231", "octocat")).await;
    harness.sign_in("def", profile("9", "hubot")).await;

    assert_eq!(rate(&harness, "abc", 5).await.status(), 204);
    // The index carries it at once.
    let index: Value = serde_json::from_slice(&harness.state.index.snapshot().bytes).unwrap();
    assert_eq!(
        index["plugins"][0]["rating"],
        json!({"average": 5.0, "count": 1})
    );

    assert_eq!(rate(&harness, "def", 2).await.status(), 204);
    assert_eq!(
        rating_of(&harness).await,
        json!({"average": 3.5, "count": 2})
    );

    // Changing a rating replaces it: still one per user.
    assert_eq!(rate(&harness, "abc", 3).await.status(), 204);
    assert_eq!(
        rating_of(&harness).await,
        json!({"average": 2.5, "count": 2})
    );
    let mine: Value = me(&harness, "abc").await.json().await.unwrap();
    assert_eq!(mine["ratings"], json!({"hello": 3}));

    // Removing it, the way the website's page does: a JSON content type
    // and no body.
    let delete = || async {
        harness
            .website_request(Method::DELETE, RATING, "abc")
            .send()
            .await
            .unwrap()
    };
    let response = delete().await;
    assert_eq!(response.status(), 204);
    assert_eq!(
        rating_of(&harness).await,
        json!({"average": 2.0, "count": 1})
    );
    // Also when there is none left to remove.
    assert_eq!(delete().await.status(), 204);
    let mine: Value = me(&harness, "abc").await.json().await.unwrap();
    assert_eq!(mine["ratings"], json!({}));

    // A body, if one is sent, is not looked at.
    let with_body = harness
        .website_request(Method::DELETE, RATING, "def")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(with_body.status(), 204);
    assert_eq!(rating_of(&harness).await, Value::Null);
}

#[tokio::test]
async fn stars_are_an_integer_from_one_to_five() {
    let harness = start().await;
    harness.sign_in("abc", profile("583231", "octocat")).await;
    for body in [
        r#"{"stars": 0}"#,
        r#"{"stars": 6}"#,
        r#"{"stars": -1}"#,
        r#"{"stars": 4.5}"#,
        r#"{"stars": "5"}"#,
        r#"{"rating": 5}"#,
        r#"{}"#,
        r#"[5]"#,
        "five",
        "",
    ] {
        let response = harness
            .website_request(Method::PUT, RATING, "abc")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{body}");
        assert_eq!(error_code(response).await, "bad_request", "{body}");
    }
    assert_eq!(rating_of(&harness).await, Value::Null);
    for stars in 1..=5 {
        assert_eq!(rate(&harness, "abc", stars).await.status(), 204);
    }
    // A charset parameter on the content type is fine.
    let response = harness
        .http
        .put(harness.at(RATING))
        .header("origin", WEBSITE_ORIGIN)
        .header("content-type", "application/json; charset=utf-8")
        .header("cookie", format!("{SESSION_COOKIE}=abc"))
        .body(r#"{"stars": 1}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
}

#[tokio::test]
async fn a_new_account_cannot_rate_yet() {
    let harness = start().await;
    let created = |days_ago: i64| {
        let time = time::OffsetDateTime::now_utc() - time::Duration::days(days_ago);
        intelicraft_marketplace::util::rfc3339(time)
    };
    let mut young = profile("77", "newcomer");
    young["created_at"] = json!(created(29));
    harness.sign_in("young", young).await;
    let mut old_enough = profile("78", "regular");
    old_enough["created_at"] = json!(created(31));
    harness.sign_in("old", old_enough).await;

    let response = rate(&harness, "young", 5).await;
    assert_eq!(response.status(), 403);
    assert_eq!(error_code(response).await, "account_too_new");
    assert_eq!(rating_of(&harness).await, Value::Null);
    // Reading is fine, and so is removing what is theirs.
    assert_eq!(me(&harness, "young").await.status(), 200);
    for target in [RATING, "/v1/me"] {
        let response = harness
            .website_request(Method::DELETE, target, "young")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 204, "{target}");
    }

    assert_eq!(rate(&harness, "old", 5).await.status(), 204);
}

#[tokio::test]
async fn an_unknown_or_hidden_plugin_cannot_be_rated() {
    let harness = start().await;
    harness.seed_plugin("shy", "octo/shy", 2).await;
    harness.seed_version("shy", "1.0.0").await;
    intelicraft_marketplace::admin::set_hidden(&harness.state.db, "shy", true)
        .await
        .unwrap();
    harness.sign_in("abc", profile("583231", "octocat")).await;

    for plugin in ["nope", "shy"] {
        let target = format!("/v1/plugins/{plugin}/rating");
        let put = harness
            .website_request(Method::PUT, &target, "abc")
            .json(&json!({"stars": 5}))
            .send()
            .await
            .unwrap();
        assert_eq!(put.status(), 404, "{plugin}");
        assert_eq!(error_code(put).await, "unknown_plugin");
        let delete = harness
            .website_request(Method::DELETE, &target, "abc")
            .send()
            .await
            .unwrap();
        assert_eq!(delete.status(), 404, "{plugin}");
    }
}

#[tokio::test]
async fn deleting_the_account_erases_the_ratings_and_is_idempotent() {
    let harness = start().await;
    harness.seed_plugin("second", "octo/second", 2).await;
    harness.seed_version("second", "1.0.0").await;
    harness.sign_in("abc", profile("583231", "octocat")).await;
    harness.sign_in("def", profile("9", "hubot")).await;

    assert_eq!(rate(&harness, "abc", 5).await.status(), 204);
    assert_eq!(rate(&harness, "def", 1).await.status(), 204);
    let second = harness
        .website_request(Method::PUT, "/v1/plugins/second/rating", "abc")
        .json(&json!({"stars": 4}))
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 204);
    assert_eq!(
        rating_of(&harness).await,
        json!({"average": 3.0, "count": 2})
    );

    // The website's backend: the user's cookie, its origin, a JSON content
    // type and no body.
    let delete_me = || async {
        harness
            .website_request(Method::DELETE, "/v1/me", "abc")
            .send()
            .await
            .unwrap()
    };
    let response = delete_me().await;
    assert_eq!(response.status(), 204);
    assert!(response.bytes().await.unwrap().is_empty());

    // Their ratings are gone and the aggregates follow, in the index the
    // server serves.
    let index: Value = serde_json::from_slice(&harness.state.index.snapshot().bytes).unwrap();
    let plugins = index["plugins"].as_array().unwrap();
    let hello = plugins
        .iter()
        .find(|plugin| plugin["id"] == "hello")
        .unwrap();
    assert_eq!(hello["rating"], json!({"average": 1.0, "count": 1}));
    let second = plugins
        .iter()
        .find(|plugin| plugin["id"] == "second")
        .unwrap();
    assert_eq!(second["rating"], json!({"average": 0.0, "count": 0}));
    let left: Vec<(String,)> = sqlx::query_as("SELECT github_user_id FROM ratings")
        .fetch_all(&harness.state.db)
        .await
        .unwrap();
    assert_eq!(left, [("9".to_owned(),)]);
    let mine: Value = me(&harness, "abc").await.json().await.unwrap();
    assert_eq!(mine["ratings"], json!({}));

    // Again, with nothing left to erase; a `{}` body is fine too.
    assert_eq!(delete_me().await.status(), 204);
    let with_body = harness
        .website_request(Method::DELETE, "/v1/me", "abc")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(with_body.status(), 204);
    assert_eq!(
        rating_of(&harness).await,
        json!({"average": 1.0, "count": 1})
    );
}

#[tokio::test]
async fn preflights_from_the_website_are_answered() {
    let harness = start().await;
    for (target, wanted) in [(RATING, "PUT"), (RATING, "DELETE"), ("/v1/me", "DELETE")] {
        let response = harness
            .http
            .request(Method::OPTIONS, harness.at(target))
            .header("origin", WEBSITE_ORIGIN)
            .header("access-control-request-method", wanted)
            .header("access-control-request-headers", "content-type")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 204, "{target}");
        let headers = response.headers();
        assert_eq!(headers["access-control-allow-origin"], WEBSITE_ORIGIN);
        assert_eq!(headers["access-control-allow-credentials"], "true");
        assert_eq!(headers["access-control-allow-methods"], "GET, PUT, DELETE");
        assert_eq!(headers["access-control-allow-headers"], "Content-Type");
        assert_eq!(headers["vary"], "Origin");
    }
    // A preflight asks the website nothing.
    assert!(
        harness
            .website
            .received_requests()
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn other_origins_get_no_cors_headers() {
    let harness = start().await;
    harness.sign_in("abc", profile("583231", "octocat")).await;
    let cors_headers = |response: &reqwest::Response| {
        response
            .headers()
            .keys()
            .filter(|name| name.as_str().starts_with("access-control-"))
            .count()
    };

    for origin in [
        "https://evil.example",
        "https://intelicraft.dev.evil.example",
        "http://intelicraft.dev",
        "https://plugins.intelicraft.dev",
        "https://intelicraft.dev:8443",
        "null",
    ] {
        let preflight = harness
            .http
            .request(Method::OPTIONS, harness.at(RATING))
            .header("origin", origin)
            .header("access-control-request-method", "PUT")
            .send()
            .await
            .unwrap();
        assert_eq!(cors_headers(&preflight), 0, "{origin}");

        let read = harness
            .http
            .get(harness.at("/v1/me"))
            .header("origin", origin)
            .header("cookie", format!("{SESSION_COOKIE}=abc"))
            .send()
            .await
            .unwrap();
        assert_eq!(cors_headers(&read), 0, "{origin}");
        assert_eq!(read.headers()["vary"], "Origin");
    }

    // The website's own reads carry the credentialed headers, errors too.
    let read = harness
        .http
        .get(harness.at("/v1/me"))
        .header("origin", WEBSITE_ORIGIN)
        .header("cookie", format!("{SESSION_COOKIE}=abc"))
        .send()
        .await
        .unwrap();
    assert_eq!(read.status(), 200);
    assert_eq!(
        read.headers()["access-control-allow-origin"],
        WEBSITE_ORIGIN
    );
    assert_eq!(read.headers()["access-control-allow-credentials"], "true");
    let signed_out = harness
        .http
        .get(harness.at("/v1/me"))
        .header("origin", WEBSITE_ORIGIN)
        .send()
        .await
        .unwrap();
    assert_eq!(signed_out.status(), 401);
    assert_eq!(
        signed_out.headers()["access-control-allow-origin"],
        WEBSITE_ORIGIN
    );
}

#[tokio::test]
async fn writes_need_the_website_origin_and_a_json_content_type() {
    let harness = start().await;
    harness.sign_in("abc", profile("583231", "octocat")).await;
    assert_eq!(rate(&harness, "abc", 5).await.status(), 204);
    let asked_before = requests_to(&harness.website, "/api/session").await;

    let write = |method: Method,
                 target: &'static str,
                 origin: Option<&'static str>,
                 content_type: Option<&'static str>| {
        let mut request = harness
            .http
            .request(method, harness.at(target))
            .header("cookie", format!("{SESSION_COOKIE}=abc"))
            .body(r#"{"stars": 1}"#);
        if let Some(origin) = origin {
            request = request.header("origin", origin);
        }
        if let Some(content_type) = content_type {
            request = request.header("content-type", content_type);
        }
        async move { request.send().await.unwrap() }
    };
    let json = Some("application/json");
    let site = Some(WEBSITE_ORIGIN);
    let cases = [
        // Another origin, or none (a form post, a script without CORS).
        (Some("https://evil.example"), json),
        (Some("https://intelicraft.dev.evil.example"), json),
        (Some("http://intelicraft.dev"), json),
        (Some("https://INTELICRAFT.dev"), json),
        (Some("null"), json),
        (None, json),
        // The content types a cross-site form can send, or none.
        (site, Some("text/plain")),
        (site, Some("application/x-www-form-urlencoded")),
        (site, Some("multipart/form-data; boundary=x")),
        (site, Some("application/jsonx")),
        (site, None),
    ];
    for (origin, content_type) in cases {
        for (method, target) in [
            (Method::PUT, RATING),
            (Method::DELETE, RATING),
            (Method::DELETE, "/v1/me"),
        ] {
            let response = write(method.clone(), target, origin, content_type).await;
            assert_eq!(
                response.status(),
                403,
                "{method} {target} from {origin:?} as {content_type:?}"
            );
            assert_eq!(error_code(response).await, "bad_origin");
        }
    }
    // Refused before the website was asked, and nothing changed.
    assert_eq!(
        requests_to(&harness.website, "/api/session").await,
        asked_before
    );
    assert_eq!(
        rating_of(&harness).await,
        json!({"average": 5.0, "count": 1})
    );
}

#[tokio::test]
async fn a_user_writing_too_fast_is_told_when_to_retry() {
    let harness = Harness::start_with(|config| {
        config.limits.user_writes = Quota::new(2, Duration::from_secs(20));
    })
    .await;
    harness.seed_plugin("hello", "octo/hello", 1).await;
    harness.seed_version("hello", "1.0.0").await;
    harness.sign_in("abc", profile("583231", "octocat")).await;
    harness.sign_in("def", profile("9", "hubot")).await;

    assert_eq!(rate(&harness, "abc", 1).await.status(), 204);
    assert_eq!(rate(&harness, "abc", 2).await.status(), 204);
    let limited = rate(&harness, "abc", 3).await;
    assert_eq!(limited.status(), 429);
    let retry_after: u64 = limited.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=20).contains(&retry_after), "{retry_after}");
    // Readable by the website's page.
    assert_eq!(
        limited.headers()["access-control-allow-origin"],
        WEBSITE_ORIGIN
    );
    assert_eq!(error_code(limited).await, "rate_limited");
    assert_eq!(
        rating_of(&harness).await,
        json!({"average": 2.0, "count": 1})
    );
    // Another user, from the same address, is not held back; reads neither.
    assert_eq!(rate(&harness, "def", 5).await.status(), 204);
    assert_eq!(me(&harness, "abc").await.status(), 200);
}

#[tokio::test]
async fn an_address_asking_too_fast_is_limited() {
    let harness = Harness::start_with(|config| {
        config.limits.account = Quota::new(1, Duration::from_secs(20));
    })
    .await;
    harness.sign_in("abc", profile("583231", "octocat")).await;
    assert_eq!(me(&harness, "abc").await.status(), 200);
    let limited = me(&harness, "abc").await;
    assert_eq!(limited.status(), 429);
    assert!(limited.headers().contains_key("retry-after"));
}
