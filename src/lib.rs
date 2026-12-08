use configs::{conf, Conf, ConfName};

pub mod artwork;
pub mod configs;
pub mod episode_identity;
pub mod feed_serving;
pub mod provider;
pub mod rss_transcodizer;
pub mod server;
pub mod transcoder;

/// Sets the process-wide rustls crypto provider, once, before any TLS connector is built.
///
/// aws-lc-rs, not ring: ring has no post-quantum key exchange (rustls 0.23.48 deprecated it).
pub fn install_crypto_provider() {
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("Failed to install rustls aws-lc-rs crypto provider");
}

#[cfg(test)]
#[ctor::ctor(unsafe)]
fn init_crypto_provider() {
    install_crypto_provider();
}

#[cfg(test)]
pub(crate) mod test_support;

pub async fn get_redis_client() -> Result<redis::aio::MultiplexedConnection, eyre::Error> {
    let redis_address = conf().get(ConfName::RedisAddress).unwrap();
    let redis_port = conf().get(ConfName::RedisPort).unwrap();
    let client = redis::Client::open(format!("redis://{}:{}/", redis_address, redis_port))?;
    let con = client.get_multiplexed_async_connection().await?;
    Ok(con)
}
