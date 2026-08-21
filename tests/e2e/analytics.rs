use crate::common::{AuthClient, TestApp};

const ORIGIN: &str = "https://analytics.example.com";
const POST_URL: &str = "https://analytics.example.com/posts/hello";
const OTHER_URL: &str = "https://analytics.example.com/posts/other";
const DESKTOP_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                          (KHTML, like Gecko) Chrome/128.0.0.0 Safari/537.36";
const MOBILE_UA: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) \
                         AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Mobile/15E148 \
                         Safari/604.1";

async fn json(response: reqwest::Response) -> serde_json::Value {
    response.json::<serde_json::Value>().await.unwrap()
}

async fn create_website(app: &TestApp, key: &str) {
    // Test-bypass users are only materialized once they authenticate, and
    // `admin_user_ids` rejects ids that have no user row yet.
    for client in [app.as_alice(), app.as_bob()] {
        let me = client
            .get(&app.url("/api/v1/auth/me"))
            .send()
            .await
            .unwrap();
        assert_eq!(me.status(), 200);
    }

    let created = app
        .as_admin()
        .post(&app.url("/api/v1/websites"))
        .json(&serde_json::json!({
            "key": key,
            "name": "Analytics Site",
            "origins": [ORIGIN],
            "admin_user_ids": [2]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
}

struct Beacon<'a> {
    event: &'a str,
    url: &'a str,
    visitor: Option<&'a str>,
    session: Option<&'a str>,
    user_agent: &'a str,
    country: Option<&'a str>,
    timezone: Option<&'a str>,
    referrer: Option<&'a str>,
}

impl<'a> Beacon<'a> {
    fn pageview(url: &'a str, visitor: &'a str, session: &'a str) -> Self {
        Self {
            event: "pageview",
            url,
            visitor: Some(visitor),
            session: Some(session),
            user_agent: DESKTOP_UA,
            country: None,
            timezone: Some("Asia/Shanghai"),
            referrer: None,
        }
    }

    async fn send(&self, app: &TestApp, client: &AuthClient) -> serde_json::Value {
        let mut body = serde_json::json!({
            "e": self.event,
            "u": self.url,
            "t": "Hello Post",
            "sw": 1920,
            "sh": 1080,
        });
        if let Some(visitor) = self.visitor {
            body["vid"] = serde_json::json!(visitor);
        }
        if let Some(session) = self.session {
            body["sid"] = serde_json::json!(session);
        }
        if let Some(timezone) = self.timezone {
            body["tz"] = serde_json::json!(timezone);
        }
        if let Some(referrer) = self.referrer {
            body["r"] = serde_json::json!(referrer);
        }

        let mut request = client
            .post(&app.url("/api/v1/analytics/collect"))
            .header("Referer", self.url)
            .header("User-Agent", self.user_agent)
            .json(&body);
        if let Some(country) = self.country {
            request = request.header("CF-IPCountry", country);
        }

        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 202, "collect should be accepted");
        json(response).await
    }
}

#[tokio::test]
async fn analytics_collects_pageviews_dedups_visitors_and_reports_dimensions() {
    let app = TestApp::start().await;
    let website_key = "analytics-site";
    create_website(&app, website_key).await;
    let anon = app.as_anon();

    // First visitor, first pageview: one PV, one UV.
    let first = Beacon::pageview(POST_URL, "visitor-aaaaaaaa", "session-aaaaaaaa")
        .send(&app, &anon)
        .await;
    assert_eq!(first["counted"], true);
    assert_eq!(first["page"]["pageviews"], 1);
    assert_eq!(first["page"]["visitors"], 1);
    assert_eq!(first["site"]["pageviews"], 1);
    assert_eq!(first["site"]["visitors"], 1);
    assert_eq!(first["online"], 1);
    assert_eq!(first["visitor_id"], "visitor-aaaaaaaa");

    // Same visitor, second page: PV grows, UV does not.
    let second = Beacon::pageview(OTHER_URL, "visitor-aaaaaaaa", "session-aaaaaaaa")
        .send(&app, &anon)
        .await;
    assert_eq!(second["site"]["pageviews"], 2);
    assert_eq!(second["site"]["visitors"], 1);
    assert_eq!(second["page"]["pageviews"], 1);

    // A different visitor on a mobile device from another country.
    let mut third = Beacon::pageview(POST_URL, "visitor-bbbbbbbb", "session-bbbbbbbb");
    third.user_agent = MOBILE_UA;
    third.country = Some("JP");
    third.referrer = Some("https://news.ycombinator.com/");
    let third = third.send(&app, &anon).await;
    assert_eq!(third["site"]["pageviews"], 3);
    assert_eq!(third["site"]["visitors"], 2);
    assert_eq!(third["page"]["pageviews"], 2);
    assert_eq!(third["page"]["visitors"], 2);
    assert_eq!(third["online"], 2);

    // Public per-page metrics resolve through the Referer, like comments do.
    let current = anon
        .get(&app.url("/api/v1/analytics/current"))
        .header("Referer", POST_URL)
        .send()
        .await
        .unwrap();
    assert_eq!(current.status(), 200);
    let current = json(current).await;
    assert_eq!(current["website_key"], website_key);
    assert_eq!(current["page"]["pageviews"], 2);
    assert_eq!(current["page"]["visitors"], 2);
    assert_eq!(current["site"]["pageviews"], 3);
    assert_eq!(current["site"]["visitors"], 2);
    assert_eq!(current["online"], 2);

    // Admin overview: range totals, live count and every breakdown.
    let overview = app
        .as_alice()
        .get(&app.url(&format!(
            "/api/v1/websites/{}/analytics/overview?range=7d",
            website_key
        )))
        .send()
        .await
        .unwrap();
    assert_eq!(overview.status(), 200);
    let overview = json(overview).await;
    assert_eq!(overview["totals"]["pageviews"], 3);
    assert_eq!(overview["totals"]["visitors"], 2);
    assert_eq!(overview["totals"]["sessions"], 2);
    assert_eq!(overview["all_time"]["pageviews"], 3);
    assert_eq!(overview["all_time"]["visitors"], 2);
    assert_eq!(overview["online"]["visitors"], 2);
    assert_eq!(overview["timeseries"].as_array().unwrap().len(), 7);

    let top_pages = overview["top_pages"].as_array().unwrap();
    assert_eq!(top_pages.len(), 2);
    assert_eq!(top_pages[0]["pageviews"], 2);
    assert_eq!(top_pages[0]["visitors"], 2);
    assert_eq!(top_pages[0]["title"], "Hello Post");
    assert_eq!(top_pages[0]["url"], POST_URL);

    let countries = overview["countries"].as_array().unwrap();
    let country_codes: Vec<&str> = countries
        .iter()
        .map(|item| item["value"].as_str().unwrap())
        .collect();
    // Two beacons carried a Shanghai timezone; the third carried a CF country header.
    assert!(country_codes.contains(&"CN"), "got {:?}", country_codes);
    assert!(country_codes.contains(&"JP"), "got {:?}", country_codes);

    let devices = overview["devices"].as_array().unwrap();
    let device_types: Vec<&str> = devices
        .iter()
        .map(|item| item["value"].as_str().unwrap())
        .collect();
    assert!(device_types.contains(&"desktop"), "got {:?}", device_types);
    assert!(device_types.contains(&"mobile"), "got {:?}", device_types);

    let referrers = overview["referrers"].as_array().unwrap();
    let sources: Vec<&str> = referrers
        .iter()
        .map(|item| item["value"].as_str().unwrap())
        .collect();
    assert!(sources.contains(&"direct"), "got {:?}", sources);
    assert!(
        sources.contains(&"news.ycombinator.com"),
        "got {:?}",
        sources
    );
}

#[tokio::test]
async fn analytics_folds_repeat_beacons_and_excludes_bots() {
    let app = TestApp::start().await;
    let website_key = "analytics-dedup";
    create_website(&app, website_key).await;
    let anon = app.as_anon();

    let beacon = Beacon::pageview(POST_URL, "visitor-cccccccc", "session-cccccccc");
    let first = beacon.send(&app, &anon).await;
    assert_eq!(first["counted"], true);
    assert_eq!(first["site"]["pageviews"], 1);

    // Immediate repeat of the same page in the same session is a heartbeat.
    let repeat = beacon.send(&app, &anon).await;
    assert_eq!(repeat["counted"], false);
    assert!(repeat["page"].is_null());
    assert_eq!(repeat["online"], 1);

    // Explicit heartbeats keep the session online without adding pageviews.
    let mut heartbeat = beacon;
    heartbeat.event = "heartbeat";
    let heartbeat_result = heartbeat.send(&app, &anon).await;
    assert_eq!(heartbeat_result["counted"], false);
    assert_eq!(heartbeat_result["online"], 1);

    let mut bot = Beacon::pageview(POST_URL, "visitor-dddddddd", "session-dddddddd");
    bot.user_agent = "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)";
    let bot_result = bot.send(&app, &anon).await;
    assert_eq!(bot_result["counted"], false);
    assert_eq!(bot_result["reason"], "bot");

    let overview = app
        .as_alice()
        .get(&app.url(&format!(
            "/api/v1/websites/{}/analytics/overview?range=today",
            website_key
        )))
        .send()
        .await
        .unwrap();
    let overview = json(overview).await;
    assert_eq!(overview["totals"]["pageviews"], 1);
    assert_eq!(overview["totals"]["visitors"], 1);
    assert_eq!(overview["totals"]["bot_pageviews"], 1);
    assert_eq!(overview["online"]["visitors"], 1);

    // `leave` drops the session out of the live set immediately.
    let mut leave = Beacon::pageview(POST_URL, "visitor-cccccccc", "session-cccccccc");
    leave.event = "leave";
    let leave_result = leave.send(&app, &anon).await;
    assert!(leave_result["online"].is_null());

    let realtime = app
        .as_alice()
        .get(&app.url(&format!(
            "/api/v1/websites/{}/analytics/realtime",
            website_key
        )))
        .send()
        .await
        .unwrap();
    assert_eq!(realtime.status(), 200);
    let realtime = json(realtime).await;
    assert_eq!(realtime["totals"]["visitors"], 0);
}

#[tokio::test]
async fn analytics_admin_endpoints_require_website_admin() {
    let app = TestApp::start().await;
    let website_key = "analytics-authz";
    create_website(&app, website_key).await;

    for path in [
        "analytics/overview",
        "analytics/timeseries",
        "analytics/breakdown",
        "analytics/realtime",
    ] {
        let url = app.url(&format!("/api/v1/websites/{}/{}", website_key, path));

        let anonymous = app.as_anon().get(&url).send().await.unwrap();
        assert_eq!(anonymous.status(), 401, "{} must require auth", path);

        let outsider = app.as_bob().get(&url).send().await.unwrap();
        assert_eq!(outsider.status(), 403, "{} must require admin", path);

        let admin = app.as_alice().get(&url).send().await.unwrap();
        assert_eq!(admin.status(), 200, "{} must allow website admin", path);
    }
}

#[tokio::test]
async fn analytics_validates_input_and_serves_the_tracker() {
    let app = TestApp::start().await;
    let website_key = "analytics-validation";
    create_website(&app, website_key).await;
    let anon = app.as_anon();

    // No URL anywhere to attribute the beacon to.
    let no_url = anon
        .post(&app.url("/api/v1/analytics/collect"))
        .json(&serde_json::json!({ "e": "pageview" }))
        .send()
        .await
        .unwrap();
    assert_eq!(no_url.status(), 400);

    let unknown_event = anon
        .post(&app.url("/api/v1/analytics/collect"))
        .header("Referer", POST_URL)
        .json(&serde_json::json!({ "e": "explode", "u": POST_URL }))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_event.status(), 422);

    let unknown_origin = anon
        .post(&app.url("/api/v1/analytics/collect"))
        .json(&serde_json::json!({ "e": "pageview", "u": "https://not-registered.example/x" }))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_origin.status(), 404);

    let missing_referer = anon
        .get(&app.url("/api/v1/analytics/current"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_referer.status(), 400);

    let bad_range = app
        .as_alice()
        .get(&app.url(&format!(
            "/api/v1/websites/{}/analytics/overview?range=7x",
            website_key
        )))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_range.status(), 422);

    let bad_dimension = app
        .as_alice()
        .get(&app.url(&format!(
            "/api/v1/websites/{}/analytics/breakdown?dimension=secrets",
            website_key
        )))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_dimension.status(), 422);

    // sendBeacon posts text/plain; the collector must accept it anyway.
    let beacon = anon
        .post(&app.url("/api/v1/analytics/collect"))
        .header("Referer", POST_URL)
        .header("Content-Type", "text/plain;charset=UTF-8")
        .body(format!(
            r#"{{"e":"pageview","u":"{}","vid":"visitor-eeeeeeee","sid":"session-eeeeeeee"}}"#,
            POST_URL
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(beacon.status(), 202);
    assert_eq!(json(beacon).await["counted"], true);

    let tracker = anon.get(&app.url("/a.js")).send().await.unwrap();
    assert_eq!(tracker.status(), 200);
    assert!(
        tracker
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("javascript")
    );
    let body = tracker.text().await.unwrap();
    assert!(body.contains("/api/v1/analytics/collect"));
}

#[tokio::test]
async fn analytics_breakdown_and_timeseries_expose_per_dimension_rows() {
    let app = TestApp::start().await;
    let website_key = "analytics-reports";
    create_website(&app, website_key).await;
    let anon = app.as_anon();

    Beacon::pageview(POST_URL, "visitor-ffffffff", "session-ffffffff")
        .send(&app, &anon)
        .await;
    let mut mobile = Beacon::pageview(OTHER_URL, "visitor-gggggggg", "session-gggggggg");
    mobile.user_agent = MOBILE_UA;
    mobile.timezone = Some("America/New_York");
    mobile.send(&app, &anon).await;

    let admin = app.as_alice();

    let countries = json(
        admin
            .get(&app.url(&format!(
                "/api/v1/websites/{}/analytics/breakdown?dimension=country&range=30d",
                website_key
            )))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(countries["dimension"], "country");
    let values: Vec<&str> = countries["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["value"].as_str().unwrap())
        .collect();
    assert!(values.contains(&"CN"), "got {:?}", values);
    assert!(values.contains(&"US"), "got {:?}", values);

    let pages = json(
        admin
            .get(&app.url(&format!(
                "/api/v1/websites/{}/analytics/breakdown?dimension=page&range=30d",
                website_key
            )))
            .send()
            .await
            .unwrap(),
    )
    .await;
    let page_rows = pages["data"].as_array().unwrap();
    assert_eq!(page_rows.len(), 2);
    assert!(page_rows.iter().all(|row| row["pageviews"] == 1));
    assert!(page_rows.iter().all(|row| row["visitors"] == 1));

    let monthly = json(
        admin
            .get(&app.url(&format!(
                "/api/v1/websites/{}/analytics/timeseries?range=30d&interval=month",
                website_key
            )))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(monthly["interval"], "month");
    let buckets = monthly["data"].as_array().unwrap();
    assert_eq!(buckets.len(), 1);
    assert_eq!(buckets[0]["pageviews"], 2);
    assert_eq!(buckets[0]["visitors"], 2);

    let bad_interval = admin
        .get(&app.url(&format!(
            "/api/v1/websites/{}/analytics/timeseries?interval=hour",
            website_key
        )))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_interval.status(), 422);
}
