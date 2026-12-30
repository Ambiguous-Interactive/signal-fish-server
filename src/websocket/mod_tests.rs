use super::*;

#[tokio::test(start_paused = true)]
async fn exclusive_deadline_rejects_completion_ready_at_or_after_boundary() {
    for (advance_by, boundary) in [
        (Duration::from_millis(10), "exact deadline"),
        (Duration::from_millis(11), "after deadline"),
    ] {
        let (release, operation) = tokio::sync::oneshot::channel();
        let deadline = Instant::now() + Duration::from_millis(10);
        let operation = std::pin::pin!(operation);
        let mut bounded = Box::pin(complete_before_deadline(deadline, operation));

        assert!(
            futures_util::poll!(&mut bounded).is_pending(),
            "{boundary}: operation must first be observed pending"
        );
        tokio::time::advance(advance_by).await;
        release.send(()).expect("release operation at boundary");

        assert_eq!(
            bounded.await,
            Err(DeadlineElapsed),
            "{boundary}: expired work must not be revived"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn exclusive_deadline_accepts_completion_before_boundary() {
    let (release, operation) = tokio::sync::oneshot::channel();
    let deadline = Instant::now() + Duration::from_millis(10);
    let operation = std::pin::pin!(operation);
    let mut bounded = Box::pin(complete_before_deadline(deadline, operation));

    assert!(
        futures_util::poll!(&mut bounded).is_pending(),
        "operation must first be observed pending"
    );
    tokio::time::advance(Duration::from_millis(9)).await;
    release.send(()).expect("release operation before boundary");

    assert_eq!(
        bounded.await,
        Ok(Ok(())),
        "completion strictly before the deadline must remain healthy"
    );
}

#[tokio::test(start_paused = true)]
async fn unrepresentable_deadline_does_not_expire_ready_work() {
    let deadline = deadline_after(Instant::now(), Duration::from_secs(u64::MAX));
    assert_eq!(
        deadline, None,
        "the extreme valid duration must exercise the overflow boundary"
    );
    assert_eq!(
        complete_before_optional_deadline(deadline, std::pin::pin!(async { 7 })).await,
        Ok(7),
        "deadline overflow must mean later than the process can represent"
    );
}
