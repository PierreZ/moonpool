#[moonpool_rpc::service(id = 0, version = 1)]
pub trait Kv {
    #[method(id = 7, schema = 1)]
    async fn get(&self, key: String) -> String;
}

fn main() {}
