use crate::{
    AppContext,
    handlers::{header_value, path_param},
    router::{AppRequest, AppResponse},
    services,
};

use super::respond_native;

const TRACKER_SCRIPT: &str = include_str!("../../assets/tracker.js");

pub async fn collect(req: AppRequest, ctx: &AppContext<'_>) -> AppResponse {
    respond_native(
        async {
            let result = services::analytics::collect(ctx, &req.headers, &req.body).await?;
            Ok(AppResponse::json(202, &result))
        }
        .await,
    )
}

pub async fn current(req: AppRequest, ctx: &AppContext<'_>) -> AppResponse {
    respond_native(
        async {
            let referer = referer(&req);
            Ok(AppResponse::json(
                200,
                &services::analytics::current_metrics(ctx, referer.as_deref()).await?,
            ))
        }
        .await,
    )
}

pub async fn overview(req: AppRequest, ctx: &AppContext<'_>) -> AppResponse {
    respond_native(
        async {
            let website_key = path_param(&req, "websiteKey")?;
            Ok(AppResponse::json(
                200,
                &services::analytics::overview(ctx, &website_key, &req.query).await?,
            ))
        }
        .await,
    )
}

pub async fn timeseries(req: AppRequest, ctx: &AppContext<'_>) -> AppResponse {
    respond_native(
        async {
            let website_key = path_param(&req, "websiteKey")?;
            Ok(AppResponse::json(
                200,
                &services::analytics::timeseries(ctx, &website_key, &req.query).await?,
            ))
        }
        .await,
    )
}

pub async fn breakdown(req: AppRequest, ctx: &AppContext<'_>) -> AppResponse {
    respond_native(
        async {
            let website_key = path_param(&req, "websiteKey")?;
            Ok(AppResponse::json(
                200,
                &services::analytics::breakdown(ctx, &website_key, &req.query).await?,
            ))
        }
        .await,
    )
}

pub async fn realtime(req: AppRequest, ctx: &AppContext<'_>) -> AppResponse {
    respond_native(
        async {
            let website_key = path_param(&req, "websiteKey")?;
            Ok(AppResponse::json(
                200,
                &services::analytics::realtime(ctx, &website_key, &req.query).await?,
            ))
        }
        .await,
    )
}

pub async fn tracker(_req: AppRequest, _ctx: &AppContext<'_>) -> AppResponse {
    AppResponse {
        status: 200,
        headers: vec![
            (
                "Content-Type".to_string(),
                "application/javascript; charset=utf-8".to_string(),
            ),
            (
                "Cache-Control".to_string(),
                "public, max-age=3600".to_string(),
            ),
        ],
        body: bytes::Bytes::from_static(TRACKER_SCRIPT.as_bytes()),
    }
}

fn referer(req: &AppRequest) -> Option<String> {
    header_value(req, "referer").or_else(|| header_value(req, "referrer"))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn request(headers: &[(&str, &str)]) -> AppRequest {
        AppRequest {
            method: "GET".to_string(),
            path: "/api/v1/analytics/current".to_string(),
            path_params: HashMap::new(),
            query: HashMap::new(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            auth_header: None,
            accept: None,
            body: bytes::Bytes::new(),
        }
    }

    #[test]
    fn referer_accepts_the_misspelled_header_too() {
        assert_eq!(
            referer(&request(&[("referer", "https://blog.example.com/a")])).as_deref(),
            Some("https://blog.example.com/a")
        );
        assert_eq!(
            referer(&request(&[("referrer", "https://blog.example.com/b")])).as_deref(),
            Some("https://blog.example.com/b")
        );
        assert_eq!(referer(&request(&[])), None);
    }

    #[test]
    fn tracker_script_is_embedded_and_self_contained() {
        assert!(TRACKER_SCRIPT.contains("/api/v1/analytics/collect"));
        assert!(TRACKER_SCRIPT.contains("data-atrium-metric"));
        assert!(!TRACKER_SCRIPT.is_empty());
    }
}
