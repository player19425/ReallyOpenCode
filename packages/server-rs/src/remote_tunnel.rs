//! OpenTunnel support for the native background service.
//!
//! When the service config has a remote route, the server keeps one outbound tunnel per device (profile `default`,
//! shared with the OpenTunnel CLI and the TypeScript client) and forwards the random route to this server's local
//! HTTP listener. TLS terminates in this process; no inbound port is opened.

use std::path::PathBuf;
use std::time::Duration;

use crate::AppState;

/// Data directory of the OpenTunnel identities (`$XDG_DATA_HOME/opentunnel`), matching the TypeScript SDK and
/// `opencode_service::delegate::tunnel_hostname`.
fn storage_root(data_dir: &std::path::Path) -> PathBuf {
    data_dir
        .parent()
        .unwrap_or(data_dir)
        .join("opentunnel")
}

/// The loopback target that accepts tunneled traffic for a server bound to `hostname:port`.
pub fn local_target(hostname: &str, port: u16) -> String {
    let host = match hostname {
        "0.0.0.0" => "127.0.0.1".to_string(),
        "::" | "[::]" => "[::1]".to_string(),
        other if other.contains(':') && !other.starts_with('[') => format!("[{other}]"),
        other => other.to_string(),
    };
    format!("{host}:{port}")
}

fn client(data_dir: &std::path::Path) -> opentunnel::Client {
    let api = std::env::var("OPENTUNNEL_API")
        .ok()
        .and_then(|value| value.parse().ok());
    opentunnel::Client::new(opentunnel::ClientOptions {
        api,
        storage: Some(opentunnel::Storage::at(storage_root(data_dir))),
        ca_cert: None,
    })
}

/// Attaches `route` to the local native server at `target`, reconnecting after transient failures and publishing
/// the public URL on `state` once the bridge attaches.
pub async fn serve(state: AppState, data_dir: PathBuf, route: String, target: String) {
    let client = client(&data_dir);
    let mut backoff = Duration::from_secs(1);
    loop {
        match client.ensure("default").await {
            Ok(identity) => {
                let mut routes = opentunnel::Routes::new();
                routes.insert(route.clone(), opentunnel::Route::new(target.clone()));
                match client.connect("default", routes) {
                    Ok(mut tunnel) => {
                        if let Err(error) = tunnel.ready().await {
                            tracing::warn!(error = %error, "OpenTunnel remote access failed to attach");
                        } else {
                            let url = format!("https://{}.{}", route, identity.hostname);
                            state.set_remote_url(Some(url.clone()));
                            tracing::info!(%url, "OpenTunnel remote access connected");
                            backoff = Duration::from_secs(1);
                            let _ = tunnel.wait().await;
                            tracing::warn!("OpenTunnel remote access disconnected; reconnecting");
                        }
                    }
                    Err(error) => {
                        tracing::warn!(error = %error, "failed to start OpenTunnel remote access");
                    }
                }
            }
            Err(error) => {
                tracing::warn!(error = %error, "failed to prepare OpenTunnel remote access");
            }
        }
        state.set_remote_url(None);
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_targets_loopback_for_wildcard_binds() {
        assert_eq!(local_target("127.0.0.1", 4096), "127.0.0.1:4096");
        assert_eq!(local_target("0.0.0.0", 4096), "127.0.0.1:4096");
        assert_eq!(local_target("::", 4096), "[::1]:4096");
        assert_eq!(local_target("::1", 4096), "[::1]:4096");
    }

    #[test]
    fn storage_root_is_beside_the_opencode_directory() {
        let dir = std::path::Path::new("/home/me/.local/share/opencode");
        assert_eq!(storage_root(dir), std::path::Path::new("/home/me/.local/share/opentunnel"));
    }
}
