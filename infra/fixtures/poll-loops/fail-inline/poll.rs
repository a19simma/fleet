fn assigned(api: &Api) {
    let ready = loop {
        if api.ready() {
            break true;
        }
        std::thread::sleep(Duration::from_secs(1));
    };
}

fn branch(api: &Api, go: bool) {
    if go { loop {
        std::thread::sleep(Duration::from_secs(1));
    } }
}

fn block(api: Api) {
    spawn(async move { loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
    } });
}
