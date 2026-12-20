use std::io::{self, ErrorKind};
use std::net::Ipv4Addr;

use tokio::net::TcpListener;

/// How many consecutive ports to try before giving up.
const MAX_PORT_ATTEMPTS: u16 = 100;

// ai: claude-sonnet-5-5 | 2026-12-16
/// Binds the first free port at or above `preferred`, on every interface.
///
/// Binding is the availability check, so there is no gap between "is it free?" and
/// "use it" for another process to slip into. The caller must publish the port it
/// actually got (`local_addr()`), never `preferred`.
///
/// All interfaces rather than loopback only: Caddy runs in Docker and reaches this
/// process through `host.docker.internal`, and that traffic does not arrive on the
/// loopback interface.
pub async fn bind_first_free(preferred: u16) -> io::Result<TcpListener> {
    for offset in 0..MAX_PORT_ATTEMPTS {
        let Some(port) = preferred.checked_add(offset) else {
            break;
        };
        match TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await {
            // The wildcard bind is claimed first; only then is loopback probed, so the
            // only race left is against the other app, which is the one we're avoiding.
            Ok(listener) if loopback_is_free(port).await? => return Ok(listener),
            Ok(_held_by_someone_on_loopback) => {}
            Err(error) if is_port_unavailable(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        ErrorKind::AddrInUse,
        format!("no free port found starting at {preferred} ({MAX_PORT_ATTEMPTS} tried)"),
    ))
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// Binds exactly `port` on every interface, and fails if it can't. For a deployment where a
/// reverse proxy has the port written into its config: moving to another port would leave the
/// server running and healthy-looking while the proxy talks to nothing.
pub async fn bind_exact(port: u16) -> io::Result<TcpListener> {
    TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await.map_err(|error| {
        io::Error::new(error.kind(), format!("cannot listen on port {port}: {error}"))
    })
}

// ai: claude-sonnet-5-5 | 2026-12-16
/// PermissionDenied counts as "unavailable" too: on Windows a port inside a
/// Hyper-V/WSL dynamic exclusion range fails to bind with WSAEACCES, not WSAEADDRINUSE.
fn is_port_unavailable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::AddrInUse | ErrorKind::PermissionDenied
    )
}

// ai: claude-sonnet-5-5 | 2026-12-16
/// Windows lets a wildcard bind succeed next to another app's loopback-only bind on the
/// same port. Caddy would still reach us (Docker traffic isn't loopback), but
/// `http://localhost:<port>` would silently lead to the other app, so treat that port as taken.
async fn loopback_is_free(port: u16) -> io::Result<bool> {
    match TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
        Ok(_probe) => Ok(true),
        Err(error) if is_port_unavailable(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn returns_the_preferred_port_when_it_is_free() {
        let probe = bind_first_free(20_000).await.unwrap();
        let free_port = probe.local_addr().unwrap().port();
        drop(probe);

        let listener = bind_first_free(free_port).await.unwrap();

        assert_eq!(listener.local_addr().unwrap().port(), free_port);
    }

    // ai: claude-sonnet-5-5 | 2026-12-19
    #[tokio::test]
    async fn bind_exact_takes_the_port_asked_for_and_refuses_to_move_when_it_is_taken() {
        let probe = bind_first_free(20_000).await.unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let listener = bind_exact(port).await.unwrap();
        assert_eq!(listener.local_addr().unwrap().port(), port);

        let error = bind_exact(port).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AddrInUse);
        assert!(error.to_string().contains(&port.to_string()), "{error}");
    }

    #[tokio::test]
    async fn skips_a_port_that_is_already_in_use() {
        let held = bind_first_free(20_000).await.unwrap();
        let held_port = held.local_addr().unwrap().port();

        let listener = bind_first_free(held_port).await.unwrap();

        assert!(listener.local_addr().unwrap().port() > held_port);
    }

    // Windows lets a wildcard bind succeed next to another app's loopback-only bind, so
    // without an explicit check we would claim a port whose localhost URL leads to
    // that other app.
    #[tokio::test]
    async fn skips_a_port_another_app_holds_on_loopback_only() {
        let held = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let held_port = held.local_addr().unwrap().port();

        let listener = bind_first_free(held_port).await.unwrap();

        assert_ne!(listener.local_addr().unwrap().port(), held_port);
    }

    #[tokio::test]
    async fn fails_instead_of_wrapping_past_the_last_port() {
        // u16::MAX is the last port; if it is taken there is nothing above it to try.
        let held = TcpListener::bind((Ipv4Addr::UNSPECIFIED, u16::MAX)).await;
        if held.is_err() {
            return; // the last port is not bindable here, so the scenario cannot be set up
        }

        let result = bind_first_free(u16::MAX).await;

        assert_eq!(result.unwrap_err().kind(), ErrorKind::AddrInUse);
    }
}
