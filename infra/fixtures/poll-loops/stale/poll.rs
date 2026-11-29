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
