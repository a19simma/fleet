async fn wait_ready(api: &Api) -> bool {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if api.ready().await {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn wrapped(api: &Api) {
    timeout(Duration::from_secs(5), async {
        while !api.ready().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .ok();
}

fn quiet() {
    loop {
        let line = next_line();
        if line.is_empty() {
            break;
        }
    }
    let text = "loop { sleep(1) }";
}

async fn inline(api: &Api, go: bool) {
    let ready = loop {
        if Instant::now() >= end {
            break false;
        }
        std::thread::sleep(Duration::from_secs(1));
    };
    if go { loop {
        if stop.is_cancelled() {
            return;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    } }
    spawn(async move { loop {
        if attempts > 3 {
            return;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    } });
}

async fn nested_both(api: &Api) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if Instant::now() >= deadline {
            return;
        }
        while !api.ready().await {
            let attempts = attempts + 1;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}
