mod app;
mod attach;
mod continuation;
mod model;
mod operations;
mod probe;
mod resident;
mod rpc;
mod sessions;
mod snapshot;
mod storage;
mod ui;

fn main() -> anyhow::Result<()> {
    app::run()
}
