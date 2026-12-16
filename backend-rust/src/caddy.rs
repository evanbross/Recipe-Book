use std::error::Error;
use std::fmt;
use std::time::Duration;

use reqwest::header::ORIGIN;
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use tokio::sync::watch;

// The constants below must match zt-common's caddy_registry.py and the infra
// repo's caddy.json; this client speaks the same admin-API protocol.

/// Host-mapped admin ports, in the order zt-common probes them. The container's
/// 2019 is remapped on some Windows machines (Hyper-V port exclusion ranges).
const ADMIN_PORTS: [u16; 3] = [2019, 3019, 7019];
const CADDY_SERVER: &str = "dev";
/// How a process inside the Caddy container reaches this one on the host.
const UPSTREAM_HOST: &str = "host.docker.internal";
const RECONCILE_INTERVAL: Duration = Duration::from_secs(120);

#[derive(Debug)]
pub enum CaddyError {
    /// No admin API answered (Caddy is down, or the request timed out).
    Unreachable(String),
    /// The admin API answered but refused the request.
    Rejected(StatusCode),
    /// The app name cannot be used as a hostname label.
    InvalidAppName(String),
}

impl fmt::Display for CaddyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreachable(detail) => write!(formatter, "Caddy admin API unreachable: {detail}"),
            Self::Rejected(status) => write!(formatter, "Caddy admin API returned {status}"),
            Self::InvalidAppName(name) => write!(
                formatter,
                "CADDY_APP_NAME {name:?} must be lowercase letters, digits and hyphens"
            ),
        }
    }
}

impl Error for CaddyError {}

// ai: claude-sonnet-5-5 | 2026-12-16
/// Registers this API with the shared dev Caddy as `<app_name>.localhost/api/*`.
pub struct CaddyClient {
    http: Client,
    host: String,
    route_id: String,
}

impl CaddyClient {
    pub fn new(app_name: &str) -> Result<Self, CaddyError> {
        // The name becomes a hostname and part of a route id, so it is checked here
        // rather than trusted from the environment.
        let valid = !app_name.is_empty()
            && !app_name.starts_with('-')
            && !app_name.ends_with('-')
            && app_name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
        if !valid {
            return Err(CaddyError::InvalidAppName(app_name.to_owned()));
        }
        // No retries: reqwest does none by default, and every caller already handles
        // failure (startup warns, the reconciler tries again at its next tick), so
        // the worst case for one call is exactly these timeouts.
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(1))
            .timeout(Duration::from_secs(3))
            .build()
            .map_err(|error| CaddyError::Unreachable(error.to_string()))?;
        Ok(Self {
            http,
            host: format!("{app_name}.localhost"),
            // Same id main.py registers for the Python API, so exactly one backend
            // owns /api for this hostname at a time (the newest registration wins).
            route_id: format!("app-{app_name}-api"),
        })
    }

    /// The URL the browser should use, with no port: Caddy serves it on :80.
    pub fn public_url(&self) -> String {
        format!("http://{}", self.host)
    }

    fn api_route(&self, port: u16) -> Value {
        json!({
            "@id": self.route_id,
            "match": [{"host": [self.host], "path": ["/api", "/api/*"]}],
            "handle": [
                {"handler": "rewrite", "strip_path_prefix": "/api"},
                {"handler": "reverse_proxy", "upstreams": [{"dial": format!("{UPSTREAM_HOST}:{port}")}]},
            ],
        })
    }

    /// Finds the admin API. A bare "something answered" is not enough: an unrelated
    /// service on one of these ports must not be mistaken for Caddy, so the answer
    /// has to be 200 with a JSON object body.
    async fn admin_url(&self) -> Result<String, CaddyError> {
        for port in ADMIN_PORTS {
            // 127.0.0.1, not "localhost": the admin port is published on IPv4
            // loopback only, and "localhost" tries ::1 first on Windows.
            let candidate = format!("http://127.0.0.1:{port}");
            let Ok(response) = self
                .http
                .get(format!("{candidate}/config/"))
                .header(ORIGIN, &candidate)
                .send()
                .await
            else {
                continue;
            };
            if response.status() == StatusCode::OK
                && response
                    .json::<Value>()
                    .await
                    .is_ok_and(|body| body.is_object())
            {
                return Ok(candidate);
            }
        }
        Err(CaddyError::Unreachable(format!(
            "nothing on 127.0.0.1 ports {ADMIN_PORTS:?}"
        )))
    }

    /// `Ok(false)` only for a confirmed 404; a failed request is an error, so a
    /// transient failure is never read as "the route is gone".
    async fn route_exists(&self, admin: &str) -> Result<bool, CaddyError> {
        let response = self
            .http
            .get(format!("{admin}/id/{}", self.route_id))
            .header(ORIGIN, admin)
            .send()
            .await
            .map_err(|error| CaddyError::Unreachable(error.to_string()))?;
        match response.status() {
            StatusCode::NOT_FOUND => Ok(false),
            status if status.is_success() => Ok(true),
            status => Err(CaddyError::Rejected(status)),
        }
    }

    // ai: claude-sonnet-5-5 | 2026-12-16
    /// Points `<app_name>.localhost/api/*` at `port`. Idempotent: an existing route
    /// is replaced in one PATCH, not deleted and re-added, so a failure partway
    /// cannot leave the host with no route.
    pub async fn register(&self, port: u16) -> Result<(), CaddyError> {
        let admin = self.admin_url().await?;
        let route = self.api_route(port);
        let request = if self.route_exists(&admin).await? {
            // PATCH, not PUT: on an existing array element PUT *inserts* a second copy,
            // which Caddy rejects as a duplicate ID (verified against the real admin API).
            self.http
                .patch(format!("{admin}/id/{}", self.route_id))
        } else {
            self.http
                .post(format!("{admin}/config/apps/http/servers/{CADDY_SERVER}/routes"))
        };
        let response = request
            .header(ORIGIN, &admin)
            .json(&route)
            .send()
            .await
            .map_err(|error| CaddyError::Unreachable(error.to_string()))?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(CaddyError::Rejected(response.status()))
        }
    }

    /// Removes the route. A route that is already gone is not an error.
    pub async fn deregister(&self) -> Result<(), CaddyError> {
        let admin = self.admin_url().await?;
        let response = self
            .http
            .delete(format!("{admin}/id/{}", self.route_id))
            .header(ORIGIN, &admin)
            .send()
            .await
            .map_err(|error| CaddyError::Unreachable(error.to_string()))?;
        match response.status() {
            StatusCode::NOT_FOUND => Ok(()),
            status if status.is_success() => Ok(()),
            status => Err(CaddyError::Rejected(status)),
        }
    }

    // ai: claude-sonnet-5-5 | 2026-12-16
    /// Safety net, not the primary mechanism: Caddy keeps routes in memory only, and
    /// has no restart hook to push, so a Caddy restart (or one that started after this
    /// process) silently drops the route. This re-registers it at a slow interval.
    /// Returns once `shutdown` changes, after any in-progress registration finishes,
    /// so the caller can safely deregister afterwards.
    pub async fn keep_registered(&self, port: u16, mut shutdown: watch::Receiver<bool>) {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(RECONCILE_INTERVAL) => {}
                _ = shutdown.changed() => return,
            }
            let admin = match self.admin_url().await {
                Ok(admin) => admin,
                Err(error) => {
                    eprintln!("[caddy] reconcile skipped: {error}");
                    continue;
                }
            };
            // Only a confirmed 404 means "missing"; an unreachable API leaves it alone.
            if matches!(self.route_exists(&admin).await, Ok(false)) {
                eprintln!("[caddy] route {} is missing; re-registering", self.route_id);
                if let Err(error) = self.register(port).await {
                    eprintln!("[caddy] re-registration failed: {error}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_strips_the_api_prefix_and_dials_the_bound_port() {
        let client = CaddyClient::new("recipe-box").unwrap();

        let route = client.api_route(8123);

        assert_eq!(route["@id"], "app-recipe-box-api");
        assert_eq!(route["match"][0]["host"][0], "recipe-box.localhost");
        assert_eq!(route["match"][0]["path"], json!(["/api", "/api/*"]));
        assert_eq!(route["handle"][0]["strip_path_prefix"], "/api");
        assert_eq!(
            route["handle"][1]["upstreams"][0]["dial"],
            "host.docker.internal:8123"
        );
    }

    // Crosses the real boundary: needs the shared dev Caddy from ../infra running.
    // Run with `cargo test -- --ignored`. The throwaway app name keeps it away from
    // the real recipe-box route.
    #[tokio::test]
    #[ignore = "needs the shared dev Caddy"]
    async fn registers_and_removes_a_route_in_the_real_caddy() {
        let client = CaddyClient::new("recipe-box-contract-test").unwrap();
        let admin = client.admin_url().await.unwrap();

        client.register(59_001).await.unwrap();
        assert!(client.route_exists(&admin).await.unwrap());
        // Registering again with another port replaces the route instead of duplicating it.
        client.register(59_002).await.unwrap();
        let stored: Value = client
            .http
            .get(format!("{admin}/id/{}", client.route_id))
            .header(ORIGIN, &admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            stored["handle"][1]["upstreams"][0]["dial"],
            "host.docker.internal:59002"
        );

        client.deregister().await.unwrap();
        assert!(!client.route_exists(&admin).await.unwrap());
        // A second removal is not an error.
        client.deregister().await.unwrap();
    }

    #[test]
    fn public_url_has_no_port() {
        assert_eq!(
            CaddyClient::new("recipe-box").unwrap().public_url(),
            "http://recipe-box.localhost"
        );
    }

    #[test]
    fn rejects_names_that_are_not_hostname_labels() {
        for name in ["", "-a", "a-", "Recipe", "a.b", "a b", "a/b", "a\"b"] {
            assert!(
                matches!(CaddyClient::new(name), Err(CaddyError::InvalidAppName(_))),
                "{name:?} should be rejected"
            );
        }
    }
}
