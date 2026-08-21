use std::collections::HashMap;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

pub const UNKNOWN_COUNTRY: &str = "XX";
const VISITOR_KEY_DOMAIN: &str = "atrium-analytics-visitor-v1";
const SESSION_KEY_DOMAIN: &str = "atrium-analytics-session-v1";
const DERIVED_SESSION_BUCKET_SECONDS: i64 = 30 * 60;
const MAX_TEXT_LEN: usize = 64;

/// Substrings that mark a request as automated. Matched against a lowercased
/// user agent, so every entry here must be lowercase.
const BOT_MARKERS: &[&str] = &[
    "bot",
    "crawl",
    "spider",
    "slurp",
    "scrap",
    "archiver",
    "curl/",
    "wget",
    "python-requests",
    "python-urllib",
    "go-http-client",
    "java/",
    "okhttp",
    "axios",
    "node-fetch",
    "libwww-perl",
    "headlesschrome",
    "phantomjs",
    "puppeteer",
    "playwright",
    "lighthouse",
    "pagespeed",
    "gtmetrix",
    "pingdom",
    "uptimerobot",
    "monitoring",
    "preview",
    "feedfetcher",
    "facebookexternalhit",
    "whatsapp",
    "telegram",
    "discord",
    "slack",
    "embedly",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub device_type: &'static str,
    pub os: &'static str,
    pub browser: &'static str,
    pub is_bot: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeoInfo {
    pub country: String,
    pub region: String,
    pub city: String,
    pub source: &'static str,
}

impl GeoInfo {
    fn unknown() -> Self {
        Self {
            country: UNKNOWN_COUNTRY.to_string(),
            region: String::new(),
            city: String::new(),
            source: "unknown",
        }
    }
}

pub fn header<'a>(headers: &'a HashMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
}

pub fn classify_user_agent(
    user_agent: &str,
    mobile_hint: Option<&str>,
    platform_hint: Option<&str>,
) -> DeviceInfo {
    let ua = user_agent.to_ascii_lowercase();
    let is_bot = BOT_MARKERS.iter().any(|marker| ua.contains(marker));
    if is_bot {
        return DeviceInfo {
            device_type: "bot",
            os: "other",
            browser: "other",
            is_bot: true,
        };
    }

    DeviceInfo {
        device_type: device_type(&ua, mobile_hint),
        os: operating_system(&ua, platform_hint),
        browser: browser(&ua),
        is_bot: false,
    }
}

fn device_type(ua: &str, mobile_hint: Option<&str>) -> &'static str {
    if ua.contains("ipad")
        || ua.contains("tablet")
        || ua.contains("kindle")
        || ua.contains("playbook")
        || (ua.contains("android") && !ua.contains("mobi"))
    {
        return "tablet";
    }
    if ua.contains("mobi")
        || ua.contains("iphone")
        || ua.contains("ipod")
        || ua.contains("windows phone")
        || ua.contains("blackberry")
    {
        return "mobile";
    }
    match mobile_hint {
        Some("?1") => "mobile",
        _ if ua.is_empty() => "unknown",
        _ => "desktop",
    }
}

fn operating_system(ua: &str, platform_hint: Option<&str>) -> &'static str {
    if ua.contains("windows") {
        return "Windows";
    }
    if ua.contains("iphone") || ua.contains("ipod") {
        return "iOS";
    }
    if ua.contains("ipad") {
        return "iPadOS";
    }
    if ua.contains("harmony") {
        return "HarmonyOS";
    }
    if ua.contains("android") {
        return "Android";
    }
    if ua.contains("cros") {
        return "ChromeOS";
    }
    if ua.contains("mac os x") || ua.contains("macintosh") {
        return "macOS";
    }
    if ua.contains("linux") || ua.contains("x11") {
        return "Linux";
    }

    // Client Hints are only consulted when the UA string gave nothing away.
    match platform_hint.map(str::trim).map(|v| v.trim_matches('"')) {
        Some("Windows") => "Windows",
        Some("macOS") => "macOS",
        Some("Android") => "Android",
        Some("iOS") => "iOS",
        Some("Chrome OS") | Some("Chromium OS") => "ChromeOS",
        Some("Linux") => "Linux",
        _ => "other",
    }
}

fn browser(ua: &str) -> &'static str {
    // Order matters: Chromium forks all keep "chrome" (and often "safari") in
    // their UA, so the most specific marker has to win.
    if ua.contains("micromessenger") {
        return "WeChat";
    }
    if ua.contains("qqbrowser") {
        return "QQ Browser";
    }
    if ua.contains("ucbrowser") || ua.contains("ubrowser") {
        return "UC Browser";
    }
    if ua.contains("samsungbrowser") {
        return "Samsung Internet";
    }
    if ua.contains("edg") {
        return "Edge";
    }
    if ua.contains("opr/") || ua.contains("opera") {
        return "Opera";
    }
    if ua.contains("vivaldi") {
        return "Vivaldi";
    }
    if ua.contains("brave") {
        return "Brave";
    }
    if ua.contains("firefox") || ua.contains("fxios") {
        return "Firefox";
    }
    if ua.contains("chrome") || ua.contains("crios") || ua.contains("chromium") {
        return "Chrome";
    }
    if ua.contains("safari") {
        return "Safari";
    }
    "other"
}

/// Resolves visitor geography from proxy headers, falling back to the
/// client-reported IANA timezone. See `docs/analytics.md` §4.1 for the
/// precedence rules and their trust assumptions.
pub fn resolve_geo(
    headers: &HashMap<String, String>,
    timezone: Option<&str>,
    trust_forwarded_geo: bool,
) -> GeoInfo {
    if trust_forwarded_geo
        && let Some(country) = country_code(header(headers, "x-atrium-geo-country"))
    {
        return GeoInfo {
            country,
            region: text(header(headers, "x-atrium-geo-region")),
            city: text(header(headers, "x-atrium-geo-city")),
            source: "forwarded",
        };
    }

    if let Some(country) = country_code(header(headers, "cf-ipcountry")) {
        return GeoInfo {
            country,
            region: text(
                header(headers, "cf-region").or_else(|| header(headers, "cf-region-code")),
            ),
            city: text(header(headers, "cf-ipcity")),
            source: "cloudflare",
        };
    }

    if let Some(country) = country_code(header(headers, "x-vercel-ip-country")) {
        return GeoInfo {
            country,
            region: text(header(headers, "x-vercel-ip-country-region")),
            city: text(header(headers, "x-vercel-ip-city")),
            source: "vercel",
        };
    }

    if let Some(country) = timezone.and_then(country_from_timezone) {
        return GeoInfo {
            country: country.to_string(),
            region: String::new(),
            city: String::new(),
            source: "timezone",
        };
    }

    GeoInfo::unknown()
}

/// Client IP, used only as HMAC input for the derived visitor key. It is never
/// persisted or returned.
pub fn client_ip(headers: &HashMap<String, String>) -> Option<&str> {
    for name in ["cf-connecting-ip", "true-client-ip", "x-real-ip"] {
        if let Some(value) = header(headers, name) {
            return Some(value);
        }
    }
    header(headers, "x-forwarded-for")
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

pub fn sanitize_client_id(raw: Option<&str>) -> Option<String> {
    let value = raw.map(str::trim).filter(|v| !v.is_empty())?;
    let valid = value.len() >= 8
        && value.len() <= 64
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    valid.then(|| value.to_string())
}

pub fn derive_visitor_key(
    salt: &[u8],
    website_key: &str,
    ip: Option<&str>,
    user_agent: Option<&str>,
    language: Option<&str>,
) -> String {
    hmac_id(
        salt,
        &[
            VISITOR_KEY_DOMAIN,
            website_key,
            ip.unwrap_or_default(),
            user_agent.unwrap_or_default(),
            language.unwrap_or_default(),
        ],
    )
}

/// Buckets derived sessions into fixed windows so that consecutive requests from
/// the same visitor land in one session even without client-side storage.
pub fn derive_session_key(salt: &[u8], visitor_key: &str, now_unix: i64) -> String {
    let bucket = now_unix / DERIVED_SESSION_BUCKET_SECONDS;
    hmac_id(
        salt,
        &[SESSION_KEY_DOMAIN, visitor_key, &bucket.to_string()],
    )
}

fn hmac_id(salt: &[u8], parts: &[&str]) -> String {
    let key = if salt.is_empty() {
        b"atrium" as &[u8]
    } else {
        salt
    };
    let mut mac = HmacSha256::new_from_slice(key).expect("hmac accepts any key length");
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            mac.update(b"|");
        }
        mac.update(part.as_bytes());
    }
    let digest = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    digest.chars().take(22).collect()
}

fn country_code(raw: Option<&str>) -> Option<String> {
    let value = raw?.trim();
    if value.len() != 2 || !value.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    let code = value.to_ascii_uppercase();
    // Cloudflare uses XX for unknown and T1 for Tor exit nodes.
    (code != UNKNOWN_COUNTRY).then_some(code)
}

pub fn text(raw: Option<&str>) -> String {
    let Some(value) = raw else {
        return String::new();
    };
    let decoded = urlencoding::decode(value)
        .map(|v| v.into_owned())
        .unwrap_or_else(|_| value.to_string());
    decoded
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_TEXT_LEN)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Maps an IANA timezone to an ISO-3166 country. Only zones that resolve
/// unambiguously to one country are listed; the rest fall through to `None` so
/// the caller reports an unknown region rather than a wrong one.
pub fn country_from_timezone(timezone: &str) -> Option<&'static str> {
    let zone = timezone.trim();
    let country = match zone {
        "Asia/Shanghai" | "Asia/Chongqing" | "Asia/Harbin" | "Asia/Urumqi" | "Asia/Kashgar"
        | "PRC" => "CN",
        "Asia/Hong_Kong" | "Hongkong" => "HK",
        "Asia/Macau" | "Asia/Macao" => "MO",
        "Asia/Taipei" | "ROC" => "TW",
        "Asia/Tokyo" | "Japan" => "JP",
        "Asia/Seoul" | "ROK" => "KR",
        "Asia/Pyongyang" => "KP",
        "Asia/Singapore" | "Singapore" => "SG",
        "Asia/Kuala_Lumpur" | "Asia/Kuching" => "MY",
        "Asia/Jakarta" | "Asia/Pontianak" | "Asia/Makassar" | "Asia/Jayapura" => "ID",
        "Asia/Manila" => "PH",
        "Asia/Bangkok" => "TH",
        "Asia/Ho_Chi_Minh" | "Asia/Saigon" => "VN",
        "Asia/Phnom_Penh" => "KH",
        "Asia/Vientiane" => "LA",
        "Asia/Yangon" | "Asia/Rangoon" => "MM",
        "Asia/Dhaka" => "BD",
        "Asia/Kathmandu" | "Asia/Katmandu" => "NP",
        "Asia/Colombo" => "LK",
        "Asia/Kolkata" | "Asia/Calcutta" => "IN",
        "Asia/Karachi" => "PK",
        "Asia/Kabul" => "AF",
        "Asia/Tehran" | "Iran" => "IR",
        "Asia/Baghdad" => "IQ",
        "Asia/Riyadh" => "SA",
        "Asia/Dubai" => "AE",
        "Asia/Qatar" => "QA",
        "Asia/Kuwait" => "KW",
        "Asia/Bahrain" => "BH",
        "Asia/Muscat" => "OM",
        "Asia/Amman" => "JO",
        "Asia/Beirut" => "LB",
        "Asia/Damascus" => "SY",
        "Asia/Jerusalem" | "Asia/Tel_Aviv" | "Israel" => "IL",
        "Asia/Nicosia" | "Asia/Famagusta" => "CY",
        "Asia/Tbilisi" => "GE",
        "Asia/Yerevan" => "AM",
        "Asia/Baku" => "AZ",
        "Asia/Almaty" | "Asia/Aqtau" | "Asia/Aqtobe" | "Asia/Atyrau" | "Asia/Oral"
        | "Asia/Qostanay" | "Asia/Qyzylorda" => "KZ",
        "Asia/Bishkek" => "KG",
        "Asia/Dushanbe" => "TJ",
        "Asia/Ashgabat" | "Asia/Ashkhabad" => "TM",
        "Asia/Tashkent" | "Asia/Samarkand" => "UZ",
        "Asia/Ulaanbaatar" | "Asia/Hovd" | "Asia/Choibalsan" => "MN",
        "Asia/Thimphu" => "BT",
        "Asia/Male" => "MV",
        "Asia/Brunei" => "BN",
        "Europe/London" | "GB" | "GB-Eire" | "Europe/Belfast" => "GB",
        "Europe/Dublin" | "Eire" => "IE",
        "Europe/Lisbon" | "Atlantic/Madeira" | "Atlantic/Azores" | "Portugal" => "PT",
        "Europe/Madrid" | "Africa/Ceuta" | "Atlantic/Canary" => "ES",
        "Europe/Paris" => "FR",
        "Europe/Brussels" => "BE",
        "Europe/Amsterdam" => "NL",
        "Europe/Luxembourg" => "LU",
        "Europe/Berlin" | "Europe/Busingen" => "DE",
        "Europe/Zurich" => "CH",
        "Europe/Vienna" => "AT",
        "Europe/Rome" => "IT",
        "Europe/Malta" => "MT",
        "Europe/Athens" => "GR",
        "Europe/Istanbul" | "Asia/Istanbul" | "Turkey" => "TR",
        "Europe/Copenhagen" => "DK",
        "Europe/Oslo" => "NO",
        "Europe/Stockholm" => "SE",
        "Europe/Helsinki" => "FI",
        "Europe/Tallinn" => "EE",
        "Europe/Riga" => "LV",
        "Europe/Vilnius" => "LT",
        "Europe/Warsaw" | "Poland" => "PL",
        "Europe/Prague" => "CZ",
        "Europe/Bratislava" => "SK",
        "Europe/Budapest" => "HU",
        "Europe/Ljubljana" => "SI",
        "Europe/Zagreb" => "HR",
        "Europe/Belgrade" => "RS",
        "Europe/Sarajevo" => "BA",
        "Europe/Skopje" => "MK",
        "Europe/Podgorica" => "ME",
        "Europe/Tirane" => "AL",
        "Europe/Bucharest" => "RO",
        "Europe/Sofia" => "BG",
        "Europe/Chisinau" | "Europe/Tiraspol" => "MD",
        "Europe/Kyiv" | "Europe/Kiev" | "Europe/Uzhgorod" | "Europe/Zaporozhye" => "UA",
        "Europe/Minsk" => "BY",
        "Europe/Reykjavik" | "Iceland" => "IS",
        "Europe/Moscow" | "Europe/Kaliningrad" | "Europe/Samara" | "Europe/Saratov"
        | "Europe/Volgograd" | "Europe/Astrakhan" | "Europe/Ulyanovsk" | "Europe/Kirov"
        | "Asia/Yekaterinburg" | "Asia/Omsk" | "Asia/Novosibirsk" | "Asia/Barnaul"
        | "Asia/Tomsk" | "Asia/Krasnoyarsk" | "Asia/Novokuznetsk" | "Asia/Irkutsk"
        | "Asia/Chita" | "Asia/Yakutsk" | "Asia/Khandyga" | "Asia/Vladivostok"
        | "Asia/Ust-Nera" | "Asia/Magadan" | "Asia/Sakhalin" | "Asia/Srednekolymsk"
        | "Asia/Kamchatka" | "Asia/Anadyr" | "W-SU" => "RU",
        "America/New_York"
        | "America/Chicago"
        | "America/Denver"
        | "America/Los_Angeles"
        | "America/Phoenix"
        | "America/Anchorage"
        | "America/Juneau"
        | "America/Sitka"
        | "America/Nome"
        | "America/Adak"
        | "America/Detroit"
        | "America/Boise"
        | "America/Indiana/Indianapolis"
        | "America/Indianapolis"
        | "America/Kentucky/Louisville"
        | "America/Menominee"
        | "America/North_Dakota/Center"
        | "Pacific/Honolulu"
        | "US/Eastern"
        | "US/Central"
        | "US/Mountain"
        | "US/Pacific"
        | "US/Alaska"
        | "US/Hawaii"
        | "US/Arizona" => "US",
        "America/Toronto"
        | "America/Vancouver"
        | "America/Edmonton"
        | "America/Winnipeg"
        | "America/Halifax"
        | "America/St_Johns"
        | "America/Regina"
        | "America/Montreal"
        | "America/Moncton"
        | "America/Whitehorse"
        | "America/Yellowknife"
        | "America/Iqaluit"
        | "Canada/Eastern"
        | "Canada/Pacific"
        | "Canada/Central"
        | "Canada/Mountain"
        | "Canada/Atlantic" => "CA",
        "America/Mexico_City"
        | "America/Monterrey"
        | "America/Tijuana"
        | "America/Cancun"
        | "America/Chihuahua"
        | "America/Hermosillo"
        | "America/Mazatlan"
        | "America/Merida"
        | "Mexico/General" => "MX",
        "America/Sao_Paulo"
        | "America/Bahia"
        | "America/Fortaleza"
        | "America/Recife"
        | "America/Manaus"
        | "America/Belem"
        | "America/Cuiaba"
        | "America/Campo_Grande"
        | "America/Porto_Velho"
        | "America/Rio_Branco"
        | "America/Noronha"
        | "Brazil/East" => "BR",
        "America/Argentina/Buenos_Aires"
        | "America/Buenos_Aires"
        | "America/Argentina/Cordoba"
        | "America/Argentina/Mendoza" => "AR",
        "America/Santiago" | "Pacific/Easter" | "Chile/Continental" => "CL",
        "America/Bogota" => "CO",
        "America/Lima" => "PE",
        "America/Caracas" => "VE",
        "America/La_Paz" => "BO",
        "America/Asuncion" => "PY",
        "America/Montevideo" => "UY",
        "America/Guayaquil" | "Pacific/Galapagos" => "EC",
        "America/Panama" => "PA",
        "America/Costa_Rica" => "CR",
        "America/Guatemala" => "GT",
        "America/El_Salvador" => "SV",
        "America/Tegucigalpa" => "HN",
        "America/Managua" => "NI",
        "America/Havana" | "Cuba" => "CU",
        "America/Santo_Domingo" => "DO",
        "America/Port-au-Prince" => "HT",
        "America/Jamaica" | "Jamaica" => "JM",
        "America/Puerto_Rico" => "PR",
        "Africa/Cairo" | "Egypt" => "EG",
        "Africa/Lagos" => "NG",
        "Africa/Accra" => "GH",
        "Africa/Abidjan" => "CI",
        "Africa/Dakar" => "SN",
        "Africa/Casablanca" => "MA",
        "Africa/Algiers" => "DZ",
        "Africa/Tunis" => "TN",
        "Africa/Tripoli" | "Libya" => "LY",
        "Africa/Khartoum" => "SD",
        "Africa/Addis_Ababa" => "ET",
        "Africa/Nairobi" => "KE",
        "Africa/Kampala" => "UG",
        "Africa/Dar_es_Salaam" => "TZ",
        "Africa/Kigali" => "RW",
        "Africa/Luanda" => "AO",
        "Africa/Kinshasa" | "Africa/Lubumbashi" => "CD",
        "Africa/Johannesburg" => "ZA",
        "Africa/Harare" => "ZW",
        "Africa/Lusaka" => "ZM",
        "Africa/Maputo" => "MZ",
        "Africa/Gaborone" => "BW",
        "Africa/Windhoek" => "NA",
        "Indian/Mauritius" => "MU",
        "Australia/Sydney"
        | "Australia/Melbourne"
        | "Australia/Brisbane"
        | "Australia/Perth"
        | "Australia/Adelaide"
        | "Australia/Darwin"
        | "Australia/Hobart"
        | "Australia/Canberra"
        | "Australia/Broken_Hill"
        | "Australia/Lord_Howe"
        | "Australia/Lindeman"
        | "Australia/Eucla" => "AU",
        "Pacific/Auckland" | "Pacific/Chatham" | "NZ" | "NZ-CHAT" => "NZ",
        "Pacific/Fiji" => "FJ",
        "Pacific/Guam" => "GU",
        "Pacific/Port_Moresby" => "PG",
        "Pacific/Noumea" => "NC",
        "Pacific/Tahiti" => "PF",
        _ => return None,
    };
    Some(country)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn classifies_common_user_agents() {
        let iphone = classify_user_agent(
            "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 \
             (KHTML, like Gecko) Version/17.0 Mobile/15E148 Safari/604.1",
            None,
            None,
        );
        assert_eq!(iphone.device_type, "mobile");
        assert_eq!(iphone.os, "iOS");
        assert_eq!(iphone.browser, "Safari");
        assert!(!iphone.is_bot);

        let windows_chrome = classify_user_agent(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
             Chrome/128.0.0.0 Safari/537.36",
            None,
            None,
        );
        assert_eq!(windows_chrome.device_type, "desktop");
        assert_eq!(windows_chrome.os, "Windows");
        assert_eq!(windows_chrome.browser, "Chrome");

        let edge = classify_user_agent(
            "Mozilla/5.0 (Windows NT 10.0) AppleWebKit/537.36 Chrome/128 Safari/537.36 Edg/128",
            None,
            None,
        );
        assert_eq!(edge.browser, "Edge");

        let android_tablet = classify_user_agent(
            "Mozilla/5.0 (Linux; Android 14; SM-X200) AppleWebKit/537.36 Chrome/128 Safari/537.36",
            None,
            None,
        );
        assert_eq!(android_tablet.device_type, "tablet");
        assert_eq!(android_tablet.os, "Android");

        let wechat = classify_user_agent(
            "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) MicroMessenger/8.0",
            None,
            None,
        );
        assert_eq!(wechat.browser, "WeChat");
    }

    #[test]
    fn detects_bots_and_ignores_their_dimensions() {
        for ua in [
            "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)",
            "curl/8.4.0",
            "python-requests/2.31.0",
            "Mozilla/5.0 HeadlessChrome/120.0.0.0",
        ] {
            let info = classify_user_agent(ua, None, None);
            assert!(info.is_bot, "expected bot for {}", ua);
            assert_eq!(info.device_type, "bot");
        }
    }

    #[test]
    fn falls_back_to_client_hints_when_ua_is_opaque() {
        let info = classify_user_agent("", Some("?1"), Some("\"Android\""));
        assert_eq!(info.device_type, "mobile");
        assert_eq!(info.os, "Android");

        let empty = classify_user_agent("", None, None);
        assert_eq!(empty.device_type, "unknown");
        assert_eq!(empty.os, "other");
    }

    #[test]
    fn geo_precedence_prefers_trusted_forwarded_headers() {
        let all = headers(&[
            ("x-atrium-geo-country", "jp"),
            ("x-atrium-geo-region", "Tokyo"),
            ("cf-ipcountry", "US"),
            ("x-vercel-ip-country", "DE"),
        ]);

        let trusted = resolve_geo(&all, Some("Asia/Shanghai"), true);
        assert_eq!(trusted.country, "JP");
        assert_eq!(trusted.region, "Tokyo");
        assert_eq!(trusted.source, "forwarded");

        let untrusted = resolve_geo(&all, Some("Asia/Shanghai"), false);
        assert_eq!(untrusted.country, "US");
        assert_eq!(untrusted.source, "cloudflare");
    }

    #[test]
    fn geo_falls_through_to_vercel_then_timezone_then_unknown() {
        let vercel = headers(&[
            ("x-vercel-ip-country", "DE"),
            ("x-vercel-ip-city", "Frankfurt%20am%20Main"),
        ]);
        let resolved = resolve_geo(&vercel, None, false);
        assert_eq!(resolved.country, "DE");
        assert_eq!(resolved.city, "Frankfurt am Main");
        assert_eq!(resolved.source, "vercel");

        let tz_only = resolve_geo(&HashMap::new(), Some("Asia/Shanghai"), false);
        assert_eq!(tz_only.country, "CN");
        assert_eq!(tz_only.source, "timezone");

        let nothing = resolve_geo(&HashMap::new(), Some("Mars/Olympus"), false);
        assert_eq!(nothing.country, UNKNOWN_COUNTRY);
        assert_eq!(nothing.source, "unknown");

        // Cloudflare's placeholder country must not win over the timezone hint.
        let cf_unknown = headers(&[("cf-ipcountry", "XX")]);
        assert_eq!(
            resolve_geo(&cf_unknown, Some("Europe/Paris"), false).country,
            "FR"
        );
    }

    #[test]
    fn client_ip_prefers_specific_headers_and_splits_forwarded_for() {
        let cf = headers(&[
            ("cf-connecting-ip", "1.1.1.1"),
            ("x-forwarded-for", "9.9.9.9"),
        ]);
        assert_eq!(client_ip(&cf), Some("1.1.1.1"));

        let xff = headers(&[("x-forwarded-for", "203.0.113.7, 10.0.0.1")]);
        assert_eq!(client_ip(&xff), Some("203.0.113.7"));

        assert_eq!(client_ip(&HashMap::new()), None);
    }

    #[test]
    fn client_ids_are_validated_by_shape() {
        assert_eq!(
            sanitize_client_id(Some("abcd1234-_XY")),
            Some("abcd1234-_XY".to_string())
        );
        assert_eq!(sanitize_client_id(Some("short")), None);
        assert_eq!(sanitize_client_id(Some("has space here")), None);
        assert_eq!(sanitize_client_id(Some(&"x".repeat(65))), None);
        assert_eq!(sanitize_client_id(None), None);
    }

    #[test]
    fn derived_keys_are_stable_and_input_sensitive() {
        let salt = b"analytics-salt";
        let a = derive_visitor_key(salt, "blog", Some("1.2.3.4"), Some("ua"), Some("zh-CN"));
        let b = derive_visitor_key(salt, "blog", Some("1.2.3.4"), Some("ua"), Some("zh-CN"));
        let c = derive_visitor_key(salt, "blog", Some("1.2.3.5"), Some("ua"), Some("zh-CN"));
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 22);

        let bucket_start = 1_700_000_000 / (30 * 60) * (30 * 60);
        assert_eq!(
            derive_session_key(salt, &a, bucket_start),
            derive_session_key(salt, &a, bucket_start + 60)
        );
        assert_ne!(
            derive_session_key(salt, &a, bucket_start),
            derive_session_key(salt, &a, bucket_start + 30 * 60)
        );
    }

    #[test]
    fn text_decodes_strips_control_chars_and_truncates() {
        assert_eq!(text(Some("S%C3%A3o%20Paulo")), "São Paulo");
        assert_eq!(text(Some("bad\u{0007}value")), "badvalue");
        assert_eq!(text(Some(&"a".repeat(200))).len(), 64);
        assert_eq!(text(None), "");
    }
}
