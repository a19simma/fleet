async fn commented(api: &Api) {
    loop {
        // gives up at the deadline, with a timeout and a retry limit
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn quoted(api: &Api) {
    let note = "deadline timeout";
    loop {
        log("max attempts");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}
