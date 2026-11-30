async fn wait_elsewhere(api: &Api) {
    loop {
        if api.ready().await {
            return;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}
