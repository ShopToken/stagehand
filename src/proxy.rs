//! The reverse proxy: an nginx that listens on localhost (an address no
//! deployment uses unless it is put there on purpose) on the configured
//! port (`proxy.port`, by default 8000) and serves each published service of
//! each deployment under its own name:
//!
//! ```text
//! http://<service>.<deployment>.<domain>:<proxy port>  ->  <deployment ip>:<publish port>
//! ```
//!
//! The default port is not 80 because macOS only lets root bind a port
//! below 1024 on a specific address.
//!
//! stagehand generates the nginx config from the database and reloads a
//! running nginx whenever that config changes (see [`sync`]).

use std::net::{Ipv4Addr, SocketAddrV4};

use anyhow::{Context, Result, bail};

use crate::daemon::{Daemon, Started, path_text};
use crate::{Store, dns, is_label};

/// The address nginx listens on: this machine only.
pub const LISTEN: Ipv4Addr = Ipv4Addr::LOCALHOST;

const CONFIG_FILE: &str = "nginx.conf";

/// One published service of one deployment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub deployment: String,
    pub service: String,
    /// The name the proxy answers to, such as `bar.foo.ltv.internal`.
    pub host: String,
    /// Where requests for that name go.
    pub upstream: SocketAddrV4,
}

impl Route {
    /// The URL that reaches this route through a proxy on `port`.
    pub fn url(&self, port: u16) -> String {
        match port {
            80 => format!("http://{}", self.host),
            port => format!("http://{}:{port}", self.host),
        }
    }
}

/// The configured port the proxy listens on. When a deployment has been put
/// on the proxy's own address, it can't be a port a service publishes.
pub fn port(store: &Store) -> Result<u16> {
    let text = store
        .config_get("proxy.port")?
        .context("no proxy.port configured")?;
    let port = match text.trim().parse::<u16>() {
        Ok(port) if port != 0 => port,
        _ => bail!("config value proxy.port `{text}` is not a port number (1-65535)"),
    };
    let deployments = store.deployment_list()?;
    if let Some(deployment) = deployments.iter().find(|d| d.ip == LISTEN) {
        let services = store.service_list()?;
        if let Some(service) = services.iter().find(|s| s.publish_port == Some(port)) {
            bail!(
                "proxy.port {port} is also the publish port of service `{}`, and deployment \
                 `{}` runs it on the proxy's address {LISTEN}; change one of them",
                service.name,
                deployment.name
            );
        }
    }
    Ok(port)
}

/// Every route the proxy serves: each service with a publish port, in each
/// deployment. Names that can't be part of a hostname (possible only for
/// ones stored before names were restricted) are left out.
pub fn routes(store: &Store) -> Result<Vec<Route>> {
    let domain = dns::domain(store)?;
    let services = store.service_list()?;
    let mut routes = Vec::new();
    for deployment in store.deployment_list()? {
        if !is_label(&deployment.name) {
            continue;
        }
        for service in &services {
            let Some(port) = service.publish_port else {
                continue;
            };
            if !is_label(&service.name) {
                continue;
            }
            routes.push(Route {
                deployment: deployment.name.clone(),
                service: service.name.clone(),
                host: format!("{}.{}.{domain}", service.name, deployment.name),
                upstream: SocketAddrV4::new(deployment.ip, port),
            });
        }
    }
    Ok(routes)
}

/// The nginx config that serves `routes` on `port`. Paths in it are relative
/// to nginx's prefix, the proxy's state directory.
fn render(port: u16, routes: &[Route]) -> String {
    let mut conf = String::from(
        "# Written by stagehand; changes are overwritten.
pid nginx.pid;
error_log error.log info;

events { }

http {
    access_log access.log;
    client_body_temp_path client_body;
    proxy_temp_path proxy;
    fastcgi_temp_path fastcgi;
    uwsgi_temp_path uwsgi;
    scgi_temp_path scgi;

    server_names_hash_bucket_size 256;
    # Uploads of any size, and streamed responses passed on as they arrive.
    client_max_body_size 0;
    proxy_buffering off;
    # Long-lived connections (WebSockets, server-sent events) stay open.
    proxy_read_timeout 1h;
    # A deployment whose address isn't set up fails fast instead of hanging.
    proxy_connect_timeout 5s;
    proxy_send_timeout 1h;

    # WebSocket upgrades, as dev servers use for hot reload.
    map $http_upgrade $connection_upgrade {
        default upgrade;
        ''      close;
    }
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection $connection_upgrade;
    proxy_set_header Host $http_host;
    proxy_set_header X-Real-IP $remote_addr;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Host $http_host;
    proxy_set_header X-Forwarded-Proto $scheme;
",
    );
    conf.push_str(&format!(
        "
    # Any name that isn't a published service.
    server {{
        listen {LISTEN}:{port} default_server;
        default_type text/plain;
        return 404 \"stagehand: no service is published as $host\\n\";
    }}
"
    ));
    for route in routes {
        conf.push_str(&format!(
            "
    server {{
        listen {LISTEN}:{port};
        server_name {host};
        location / {{
            proxy_pass http://{upstream};
        }}
    }}
",
            host = route.host,
            upstream = route.upstream,
        ));
    }
    conf.push_str("}\n");
    conf
}

fn daemon(store: &Store) -> Daemon {
    Daemon {
        program: "nginx",
        dir: store.dir().join("nginx"),
    }
}

/// The arguments that point nginx at stagehand's config and state directory,
/// followed by `extra`.
fn nginx_args(daemon: &Daemon, extra: &[&str]) -> Result<Vec<String>> {
    // nginx wants its prefix to end in a slash.
    let prefix = format!("{}/", path_text(&daemon.dir)?);
    let mut args = vec![
        "-p".to_string(),
        prefix.clone(),
        "-c".to_string(),
        format!("{prefix}{CONFIG_FILE}"),
        // The log used before the config is read; without it nginx tries a
        // system path it can't write to.
        "-e".to_string(),
        format!("{prefix}error.log"),
    ];
    args.extend(extra.iter().map(|arg| arg.to_string()));
    Ok(args)
}

fn run_nginx(daemon: &Daemon, extra: &[&str]) -> Result<()> {
    let args = nginx_args(daemon, extra)?;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    daemon.run(&args)
}

/// The process id of the running proxy, if any.
pub fn running(store: &Store) -> Option<u32> {
    daemon(store).pid()
}

/// Start the proxy in the background, or bring a running one up to date.
pub fn start(store: &Store) -> Result<Started> {
    let daemon = daemon(store);
    if daemon.pid().is_some() {
        sync_proxy(store, &daemon)?;
        return Ok(Started::AlreadyRunning);
    }
    daemon.write(CONFIG_FILE, &render(port(store)?, &routes(store)?))?;
    run_nginx(&daemon, &["-t", "-q"])?;
    run_nginx(&daemon, &[])?;
    daemon.wait_until_running()?;
    Ok(Started::Started)
}

/// Stop the proxy. Returns whether it was running.
pub fn stop(store: &Store) -> Result<bool> {
    daemon(store).stop()
}

/// Bring a running proxy and name server up to date with the database. Call
/// this after changing services, deployments or config; it does nothing when
/// they aren't running or nothing relevant changed.
pub fn sync(store: &Store) -> Result<()> {
    sync_proxy(store, &daemon(store))?;
    dns::sync(store)
}

fn sync_proxy(store: &Store, daemon: &Daemon) -> Result<()> {
    if daemon.pid().is_none() {
        return Ok(());
    }
    if daemon.write(CONFIG_FILE, &render(port(store)?, &routes(store)?))? {
        run_nginx(daemon, &["-t", "-q"])?;
        daemon.signal("HUP")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deployment::DeploymentUpdate;
    use crate::service::ServiceUpdate;

    fn store_with_services(dir: &tempfile::TempDir) -> Result<Store> {
        let store = Store::open(&dir.path().join("stagehand.db"))?;
        for (name, publish_port) in [("bar", Some(7070)), ("api", Some(3100)), ("worker", None)] {
            let repo = dir.path().join(name);
            std::fs::create_dir_all(repo.join(".git"))?;
            store.service_set(
                name,
                &ServiceUpdate {
                    repo: Some(repo),
                    start: Some("run".into()),
                    publish_port: Some(publish_port),
                    ..Default::default()
                },
            )?;
        }
        Ok(store)
    }

    #[test]
    fn every_published_service_of_every_deployment_gets_a_route() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = store_with_services(&dir)?;
        store.deployment_set("foo", &DeploymentUpdate::default())?;

        let routes: Vec<(String, String)> = routes(&store)?
            .into_iter()
            .map(|route| (route.host, route.upstream.to_string()))
            .collect();
        let expected = [
            ("api.default.ltv.internal", "127.42.0.1:3100"),
            ("bar.default.ltv.internal", "127.42.0.1:7070"),
            ("api.foo.ltv.internal", "127.42.0.2:3100"),
            ("bar.foo.ltv.internal", "127.42.0.2:7070"),
        ]
        .map(|(host, upstream)| (host.to_string(), upstream.to_string()));
        assert_eq!(routes, expected);
        Ok(())
    }

    #[test]
    fn routes_follow_the_configured_domain() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = store_with_services(&dir)?;
        store.config_set("dns.domain", "dev.test")?;
        assert_eq!(routes(&store)?[0].host, "api.default.dev.test");
        Ok(())
    }

    #[test]
    fn the_port_comes_from_config_and_defaults_to_8000() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = store_with_services(&dir)?;
        assert_eq!(port(&store)?, 8000);
        store.config_set("proxy.port", "8080")?;
        assert_eq!(port(&store)?, 8080);
        for bad in ["0", "http", "70000"] {
            store.config_set("proxy.port", bad)?;
            assert!(port(&store).is_err(), "{bad}");
        }

        // A published port is fine, until a deployment shares the proxy's
        // address.
        store.config_set("proxy.port", "7070")?;
        assert_eq!(port(&store)?, 7070);
        let on_localhost = DeploymentUpdate {
            ip: Some(LISTEN),
            ..Default::default()
        };
        store.deployment_set("local", &on_localhost)?;
        assert!(port(&store).is_err());
        Ok(())
    }

    #[test]
    fn the_config_has_a_server_per_route_and_a_fallback() {
        let routes = [Route {
            deployment: "foo".into(),
            service: "bar".into(),
            host: "bar.foo.ltv.internal".into(),
            upstream: SocketAddrV4::new(Ipv4Addr::new(127, 42, 0, 1), 7070),
        }];
        let conf = render(80, &routes);
        assert!(conf.contains("listen 127.0.0.1:80 default_server;"));
        assert!(conf.contains("server_name bar.foo.ltv.internal;"));
        assert!(conf.contains("proxy_pass http://127.42.0.1:7070;"));
        assert_eq!(conf.matches("listen 127.0.0.1:80;").count(), 1);
        assert_eq!(conf.matches('{').count(), conf.matches('}').count());
    }

    #[test]
    fn urls_leave_out_the_default_port() {
        let route = Route {
            deployment: "foo".into(),
            service: "bar".into(),
            host: "bar.foo.ltv.internal".into(),
            upstream: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 7070),
        };
        assert_eq!(route.url(80), "http://bar.foo.ltv.internal");
        assert_eq!(route.url(8080), "http://bar.foo.ltv.internal:8080");
    }
}
