use reqwest::{Certificate, Client, ClientBuilder};

/// 使用内置的 Mozilla 根证书创建 HTTP 客户端配置。
pub fn client_builder() -> ClientBuilder {
    let certificates = webpki_root_certs::TLS_SERVER_ROOT_CERTS
        .iter()
        .map(|certificate| {
            Certificate::from_der(certificate.as_ref()).expect("无法读取内置的 Mozilla 根证书")
        });

    Client::builder().tls_certs_only(certificates)
}
