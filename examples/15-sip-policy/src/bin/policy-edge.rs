use sip_policy_examples::edge::{EdgeConfig, EdgeNode};
use std::env;
use std::error::Error;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let args = env::args().skip(1).collect::<Vec<_>>();
    let [public_bind, trunk_bind, public_backend, trunk_backend] = args.as_slice() else {
        return Err(
            "usage: policy-edge PUBLIC_BIND TRUNK_BIND PUBLIC_BACKEND TRUNK_BACKEND".into(),
        );
    };
    let mut config = EdgeConfig::loopback(
        public_backend.parse()?,
        trunk_backend.parse()?,
        env::var("RVOIP_EDGE_TRUNK_USER")?,
        env::var("RVOIP_EDGE_TRUNK_PASSWORD")?,
    );
    config.public_bind = public_bind.parse()?;
    config.trunk_bind = trunk_bind.parse()?;
    let edge = EdgeNode::start(config).await?;
    println!("Edge public listener {}", edge.public_addr());
    println!("Edge authenticated trunk listener {}", edge.trunk_addr());
    tokio::signal::ctrl_c().await?;
    edge.stop().await;
    Ok(())
}
