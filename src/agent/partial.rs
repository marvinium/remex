use tokio::sync::mpsc;

pub(crate) type Partials = mpsc::UnboundedSender<String>;

tokio::task_local! {
    static PARTIALS: Partials;
}

pub(crate) fn scope<F>(
    partials: Partials,
    fut: F,
) -> tokio::task::futures::TaskLocalFuture<Partials, F>
where
    F: std::future::Future,
{
    PARTIALS.scope(partials, fut)
}

pub(crate) fn report_partial(text: String) -> bool {
    PARTIALS.try_with(|partials| partials.send(text).is_ok()).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_partial_reported_while_the_future_is_being_canceled_still_reaches_the_host() {
        struct ReportOnDrop;
        impl Drop for ReportOnDrop {
            fn drop(&mut self) {
                assert!(report_partial("half of it".into()));
            }
        }
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut running = Box::pin(scope(tx, async {
            let _produced = ReportOnDrop;
            std::future::pending::<()>().await;
        }));
        assert!(futures::poll!(&mut running).is_pending());
        drop(running);
        assert_eq!(rx.recv().await.as_deref(), Some("half of it"));
    }

    #[tokio::test]
    async fn a_dropped_executor_makes_the_report_say_it_did_not_land() {
        let (tx, rx) = mpsc::unbounded_channel();
        drop(rx);
        assert!(!scope(tx, async { report_partial("lost".into()) }).await);
    }

    #[test]
    fn a_partial_reported_outside_a_scope_does_not_land() {
        assert!(!report_partial("nowhere".into()));
    }
}
