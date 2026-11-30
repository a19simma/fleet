async fn outer(api: &Api) {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        loop {
            let deadline = Instant::now() + Duration::from_secs(5);
            if Instant::now() >= deadline {
                break;
            }
        }
    }
}
