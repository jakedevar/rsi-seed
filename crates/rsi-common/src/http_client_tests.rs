use std::io::Read;
use std::net::TcpListener;
use std::sync::mpsc;
use std::time::Duration;

use rustls::SignatureScheme;
use rustls::crypto::ring;
use rustls::server::Acceptor;

struct Hello {
    server_name: Option<String>,
    alpn: Vec<Vec<u8>>,
    signature_schemes: Vec<SignatureScheme>,
}

fn read_hello(stream: &mut impl Read) -> Hello {
    let mut acceptor = Acceptor::default();
    loop {
        assert!(
            acceptor.read_tls(stream).expect("read ClientHello") > 0,
            "connection closed before a ClientHello"
        );
        let Ok(accepted) = acceptor.accept() else {
            panic!("unreadable ClientHello");
        };
        if let Some(accepted) = accepted {
            let hello = accepted.client_hello();
            return Hello {
                server_name: hello.server_name().map(str::to_owned),
                alpn: hello
                    .alpn()
                    .map(|names| names.map(<[u8]>::to_vec).collect())
                    .unwrap_or_default(),
                signature_schemes: hello.signature_schemes().to_vec(),
            };
        }
    }
}

#[test]
fn the_client_hello_offers_http1_with_sni_through_ring() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    let (sent, received) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        sent.send(read_hello(&mut stream)).expect("report");
    });
    let client = super::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(20))
        .build()
        .expect("client");
    let outcome = client.get(format!("https://localhost:{port}/")).send();
    let hello = received
        .recv_timeout(Duration::from_secs(20))
        .expect("ClientHello");
    server.join().expect("server");

    assert!(outcome.is_err(), "the server never completed a handshake");
    assert_eq!(hello.server_name.as_deref(), Some("localhost"));
    assert_eq!(hello.alpn, [b"http/1.1".to_vec()]);
    assert_eq!(
        hello.signature_schemes,
        ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    );
}

#[test]
fn the_trust_anchors_are_the_compiled_mozilla_roots() {
    let roots = super::root_store().roots;
    assert!(!roots.is_empty());
    assert_eq!(roots.as_slice(), webpki_roots::TLS_SERVER_ROOTS);
}

#[test]
fn a_client_built_around_this_module_has_no_crypto_provider_to_fall_back_on() {
    assert!(
        std::panic::catch_unwind(reqwest::Client::new).is_err(),
        "a bare reqwest client built: a provider feature is on, so it would trust the OS store"
    );
}
