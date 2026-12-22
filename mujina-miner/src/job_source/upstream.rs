//! Upstream pool endpoint URL parsing and protocol dispatch.
//!
//! Recognizes Stratum V1 (`stratum+tcp://`, or bare `host:port`) and Stratum
//! Local (`stratum-local://`, `stratum-local+tcp://`, `stratum-local+unix://`)
//! endpoints from `MUJINA_POOL_URL`.

use std::fmt;
use std::path::PathBuf;

use stratum_local::DEFAULT_PORT as STRATUM_LOCAL_DEFAULT_PORT;
use thiserror::Error;

/// Transport endpoint for an upstream mining server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportEndpoint {
    /// TCP host and port.
    Tcp { host: String, port: u16 },
    /// Unix domain socket path.
    Unix(PathBuf),
}

impl fmt::Display for TransportEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tcp { host, port } => {
                if host.contains(':') {
                    write!(f, "[{host}]:{port}")
                } else {
                    write!(f, "{host}:{port}")
                }
            }
            Self::Unix(path) => write!(f, "unix://{}", path.display()),
        }
    }
}

/// Mining protocol selected by the pool URL scheme.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Protocol {
    /// Stratum V1 (`stratum+tcp://` or bare `host:port`).
    StratumV1,
    /// Stratum Local (`stratum-local://`, `stratum-local+tcp://`, or `stratum-local+unix://`).
    StratumLocal,
}

/// Parsed upstream pool endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// Transport address (TCP host:port or Unix socket path).
    pub transport: TransportEndpoint,
    /// Protocol to speak on this endpoint.
    pub protocol: Protocol,
}

/// Errors returned when parsing a pool URL.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ParseEndpointError {
    #[error("empty pool URL")]
    Empty,
    #[error("unsupported pool URL scheme '{0}'")]
    UnsupportedScheme(String),
    #[error("missing host in pool URL")]
    MissingHost,
    #[error("missing port in pool URL")]
    MissingPort,
    #[error("invalid port '{0}' in pool URL")]
    InvalidPort(String),
    #[error("invalid IPv6 address in pool URL")]
    InvalidIpv6,
    #[error("missing Unix socket path in pool URL")]
    MissingUnixPath,
}

impl Endpoint {
    /// Parse a pool URL into a validated [`Endpoint`].
    ///
    /// Supported forms:
    /// - `stratum+tcp://host:port` (or bare `host:port`) -> [`Protocol::StratumV1`]
    /// - `stratum-local://host[:port]` (default port 3332) -> [`Protocol::StratumLocal`]
    /// - `stratum-local+tcp://host[:port]` (default port 3332) -> [`Protocol::StratumLocal`]
    /// - `stratum-local+unix:///path/to/socket` -> [`Protocol::StratumLocal`]
    pub fn parse(url: &str) -> Result<Self, ParseEndpointError> {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return Err(ParseEndpointError::Empty);
        }

        if let Some((scheme, rest)) = trimmed.split_once("://") {
            let scheme_lower = scheme.to_ascii_lowercase();
            match scheme_lower.as_str() {
                "stratum+tcp" => {
                    let authority = strip_path(rest);
                    let (host, port) = parse_host_port(authority, None)?;
                    Ok(Self {
                        transport: TransportEndpoint::Tcp { host, port },
                        protocol: Protocol::StratumV1,
                    })
                }
                "stratum-local" | "stratum-local+tcp" => {
                    let authority = strip_path(rest);
                    let (host, port) =
                        parse_host_port(authority, Some(STRATUM_LOCAL_DEFAULT_PORT))?;
                    Ok(Self {
                        transport: TransportEndpoint::Tcp { host, port },
                        protocol: Protocol::StratumLocal,
                    })
                }
                "stratum-local+unix" => {
                    if rest.is_empty() {
                        return Err(ParseEndpointError::MissingUnixPath);
                    }
                    Ok(Self {
                        transport: TransportEndpoint::Unix(PathBuf::from(rest)),
                        protocol: Protocol::StratumLocal,
                    })
                }
                _ => Err(ParseEndpointError::UnsupportedScheme(scheme.to_string())),
            }
        } else {
            let authority = strip_path(trimmed);
            let (host, port) = parse_host_port(authority, None)?;
            Ok(Self {
                transport: TransportEndpoint::Tcp { host, port },
                protocol: Protocol::StratumV1,
            })
        }
    }
}

fn strip_path(s: &str) -> &str {
    // Strip optional userinfo (`user@`) and path (`/foo`).
    let no_path = s.split('/').next().unwrap_or(s);
    match no_path.rsplit_once('@') {
        Some((_, host_port)) => host_port,
        None => no_path,
    }
}

fn parse_host_port(
    authority: &str,
    default_port: Option<u16>,
) -> Result<(String, u16), ParseEndpointError> {
    if authority.is_empty() {
        return Err(ParseEndpointError::MissingHost);
    }

    if let Some(after_open) = authority.strip_prefix('[') {
        let (ipv6, rest) = after_open
            .split_once(']')
            .ok_or(ParseEndpointError::InvalidIpv6)?;
        if ipv6.is_empty() {
            return Err(ParseEndpointError::MissingHost);
        }
        let port = if rest.is_empty() {
            default_port.ok_or(ParseEndpointError::MissingPort)?
        } else if let Some(port_str) = rest.strip_prefix(':') {
            parse_port(port_str)?
        } else {
            return Err(ParseEndpointError::InvalidIpv6);
        };
        Ok((ipv6.to_string(), port))
    } else if let Some((host, port_str)) = authority.rsplit_once(':') {
        if host.is_empty() {
            return Err(ParseEndpointError::MissingHost);
        }
        let port = parse_port(port_str)?;
        Ok((host.to_string(), port))
    } else {
        let port = default_port.ok_or(ParseEndpointError::MissingPort)?;
        Ok((authority.to_string(), port))
    }
}

fn parse_port(port_str: &str) -> Result<u16, ParseEndpointError> {
    let port: u16 = port_str
        .parse()
        .map_err(|_| ParseEndpointError::InvalidPort(port_str.to_string()))?;
    if port == 0 {
        return Err(ParseEndpointError::InvalidPort(port_str.to_string()));
    }
    Ok(port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_stratum_v1_with_scheme() {
        let ep = Endpoint::parse("stratum+tcp://pool.example.com:3333").unwrap();
        assert_eq!(
            ep.transport,
            TransportEndpoint::Tcp {
                host: "pool.example.com".into(),
                port: 3333
            }
        );
        assert_eq!(ep.protocol, Protocol::StratumV1);
    }

    #[test]
    fn parse_stratum_v1_bare_and_ipv6() {
        let ep = Endpoint::parse("192.168.1.1:3333").unwrap();
        assert_eq!(
            ep.transport,
            TransportEndpoint::Tcp {
                host: "192.168.1.1".into(),
                port: 3333
            }
        );
        assert_eq!(ep.protocol, Protocol::StratumV1);

        let ep = Endpoint::parse("[::1]:3333").unwrap();
        assert_eq!(
            ep.transport,
            TransportEndpoint::Tcp {
                host: "::1".into(),
                port: 3333
            }
        );
        assert_eq!(ep.protocol, Protocol::StratumV1);
    }

    #[test]
    fn parse_stratum_local_default_and_explicit_port() {
        let ep = Endpoint::parse("stratum-local://pi-bitcoin").unwrap();
        assert_eq!(
            ep.transport,
            TransportEndpoint::Tcp {
                host: "pi-bitcoin".into(),
                port: 3332
            }
        );
        assert_eq!(ep.protocol, Protocol::StratumLocal);

        let ep = Endpoint::parse("stratum-local+tcp://192.168.1.160:4332").unwrap();
        assert_eq!(
            ep.transport,
            TransportEndpoint::Tcp {
                host: "192.168.1.160".into(),
                port: 4332
            }
        );
        assert_eq!(ep.protocol, Protocol::StratumLocal);

        let ep = Endpoint::parse("stratum-local://[::1]").unwrap();
        assert_eq!(
            ep.transport,
            TransportEndpoint::Tcp {
                host: "::1".into(),
                port: 3332
            }
        );
        assert_eq!(ep.protocol, Protocol::StratumLocal);
    }

    #[test]
    fn parse_stratum_local_unix() {
        let ep = Endpoint::parse("stratum-local+unix:///run/sl/bitcoind.sock").unwrap();
        assert_eq!(
            ep.transport,
            TransportEndpoint::Unix(PathBuf::from("/run/sl/bitcoind.sock"))
        );
        assert_eq!(ep.protocol, Protocol::StratumLocal);

        assert_eq!(
            Endpoint::parse("stratum-local+unix://"),
            Err(ParseEndpointError::MissingUnixPath)
        );
    }

    #[test]
    fn parse_unsupported_scheme_errors() {
        for url in [
            "http://pool.example.com:3333",
            "stratum://pool.example.com:3333",
            "stratum+tls://pool.example.com:3333",
        ] {
            assert!(matches!(
                Endpoint::parse(url),
                Err(ParseEndpointError::UnsupportedScheme(_))
            ));
        }
    }
}
