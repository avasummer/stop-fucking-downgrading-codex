mod app;
mod model;
mod probe;
mod rpc;
mod sessions;
mod snapshot;
mod storage;
mod ui;

fn main() -> anyhow::Result<()> {
    app::run()
}
