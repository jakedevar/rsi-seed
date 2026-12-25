use std::sync::Arc;

use rustls::crypto::ring;
use rustls::{ClientConfig, RootCertStore};

pub struct Client;

impl Client {
    #[must_use]
    pub fn builder() -> reqwest::ClientBuilder {
        reqwest::Client::builder().tls_backend_preconfigured(tls_config())
    }

    /// # Panics
    /// When the client cannot be built.
    #[allow(clippy::new_ret_no_self)]
    #[must_use]
    pub fn new() -> reqwest::Client {
        Self::builder().build().expect("HTTP client build")
    }
}

#[cfg(feature = "reqwest-blocking-client")]
pub mod blocking {
    pub struct Client;

    impl Client {
        #[must_use]
        pub fn builder() -> reqwest::blocking::ClientBuilder {
            reqwest::blocking::Client::builder().tls_backend_preconfigured(super::tls_config())
        }
    }
}

// #7829: reqwest 0.13 defaults to the OS verifier and aws-lc; this keeps 0.12's ring, Mozilla roots and HTTP/1.1.
fn tls_config() -> ClientConfig {
    let mut config = ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_protocol_versions(rustls::ALL_VERSIONS)
        .expect("ring serves every rustls protocol version")
        .with_root_certificates(root_store())
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config
}

fn root_store() -> RootCertStore {
    RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    }
}

#[cfg(all(test, feature = "reqwest-blocking-client"))]
#[path = "http_client_tests.rs"]
mod tests;
