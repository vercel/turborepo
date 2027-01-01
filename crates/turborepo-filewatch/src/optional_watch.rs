use futures::FutureExt;
use tokio::sync::watch::{self, Ref, error::RecvError};

#[derive(Debug)]
pub struct OptionalWatch<T>(watch::Receiver<Option<T>>);

impl<T> Clone for OptionalWatch<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> OptionalWatch<T> {
    /// Create a new `OptionalWatch` with no initial value.
    ///
    /// Keep in mind that when the sender is dropped, down stream
    /// dependencies that are currently waiting will get a RecvError.
    pub fn new() -> (watch::Sender<Option<T>>, OptionalWatch<T>) {
        let (tx, rx) = watch::channel(None);
        (tx, OptionalWatch(rx))
    }

    /// Wait for the value to be available and then return it.
    ///
    /// If you receive a `RecvError`, the sender has been dropped, meaning you
    /// will not receive any more updates. For efficiencies sake, you should
    /// exit the task and drop any senders to other dependencies so that the
    /// exit can propagate up the chain.
    pub async fn get(&mut self) -> Result<SomeRef<'_, T>, RecvError> {
        let recv = self.0.wait_for(|f| f.is_some()).await?;
        Ok(SomeRef(recv))
    }

    pub fn get_immediate(&mut self) -> Option<Result<SomeRef<'_, T>, RecvError>> {
        self.get().now_or_never()
    }
}

pub struct SomeRef<'a, T>(pub(crate) Ref<'a, Option<T>>);

impl<T> std::ops::Deref for SomeRef<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        match self.0.as_ref() {
            Some(value) => value,
            None => unreachable!("checked"),
        }
    }
}

#[cfg(test)]
mod test {
    use std::{pin::Pin, task::Poll};

    use futures::FutureExt;
    use proptest::{
        prelude::*,
        test_runner::{Config as ProptestConfig, FileFailurePersistence},
    };
    use tokio::sync::watch::error::RecvError;

    use super::OptionalWatch;

    const DEFAULT_CASES: u32 = 128;
    const EXTENDED_CASES: u32 = 2048;

    fn proptest_config(cases: u32) -> ProptestConfig {
        ProptestConfig {
            cases,
            failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
                "proptest-regressions",
            ))),
            ..ProptestConfig::default()
        }
    }

    fn block_on_current_thread<F: std::future::Future<Output = ()>>(future: F) {
        thread_local! {
            static RUNTIME: tokio::runtime::Runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .expect("current-thread tokio runtime");
        }
        RUNTIME.with(|rt| rt.block_on(tokio::task::unconstrained(future)));
    }

    type WaiterFuture = Pin<Box<dyn std::future::Future<Output = Result<u16, RecvError>>>>;

    struct PendingWaiter {
        future: WaiterFuture,
    }

    impl PendingWaiter {
        fn spawn(mut watch: OptionalWatch<u16>) -> Self {
            Self {
                future: Box::pin(async move { watch.get().await.map(|value| *value) }),
            }
        }

        fn poll_now(&mut self) -> Poll<Result<u16, RecvError>> {
            match self.future.as_mut().now_or_never() {
                Some(result) => Poll::Ready(result),
                None => Poll::Pending,
            }
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum WatchOp {
        SendSome(u16),
        SendNone,
        CloneReceiver(usize),
        DropReceiver(usize),
        ReadImmediate(usize),
        ReadAsync(usize),
        SpawnWaiter(usize),
        DropSender,
    }

    fn watch_op_strategy() -> impl Strategy<Value = WatchOp> {
        prop_oneof![
            4 => (0u16..16).prop_map(WatchOp::SendSome),
            3 => Just(WatchOp::SendNone),
            2 => (0usize..4).prop_map(WatchOp::CloneReceiver),
            1 => (0usize..4).prop_map(WatchOp::DropReceiver),
            3 => (0usize..4).prop_map(WatchOp::ReadImmediate),
            3 => (0usize..4).prop_map(WatchOp::ReadAsync),
            3 => (0usize..4).prop_map(WatchOp::SpawnWaiter),
            1 => Just(WatchOp::DropSender),
        ]
    }

    struct OptionalWatchModel {
        value: Option<u16>,
        sender_open: bool,
    }

    impl OptionalWatchModel {
        fn expected_immediate(&self) -> Option<Result<u16, ()>> {
            match (self.value, self.sender_open) {
                (Some(value), _) => Some(Ok(value)),
                (None, true) => None,
                (None, false) => Some(Err(())),
            }
        }
    }

    fn assert_result_matches(
        actual: Option<Result<u16, RecvError>>,
        expected: Option<Result<u16, ()>>,
    ) {
        match (actual, expected) {
            (None, None) => {}
            (Some(Ok(actual)), Some(Ok(expected))) => assert_eq!(actual, expected),
            (Some(Err(RecvError { .. })), Some(Err(()))) => {}
            (actual, expected) => panic!("expected {expected:?}, got {actual:?}"),
        }
    }

    async fn run_optional_watch_sequence(ops: &[WatchOp]) {
        let (tx, rx) = OptionalWatch::<u16>::new();
        let mut sender = Some(tx);
        let mut receivers = vec![rx];
        let mut waiters: Vec<PendingWaiter> = Vec::new();
        let mut model = OptionalWatchModel {
            value: None,
            sender_open: true,
        };

        let check_waiters = |waiters: &mut Vec<PendingWaiter>, model: &OptionalWatchModel| {
            let expected = model.expected_immediate();
            let mut still_pending = Vec::new();
            for mut waiter in waiters.drain(..) {
                match (waiter.poll_now(), expected) {
                    (Poll::Pending, None) => still_pending.push(waiter),
                    (Poll::Ready(result), Some(expected)) => {
                        assert_result_matches(Some(result), Some(expected));
                    }
                    (Poll::Ready(result), None) => {
                        panic!("waiter resolved unexpectedly while value is None: {result:?}");
                    }
                    (Poll::Pending, Some(expected)) => {
                        panic!("waiter remained pending despite observable state {expected:?}");
                    }
                }
            }
            *waiters = still_pending;
        };

        for &op in ops {
            match op {
                WatchOp::SendSome(value) => {
                    if let Some(tx) = sender.as_ref() {
                        let send_result = tx.send(Some(value));
                        if receivers.is_empty() && waiters.is_empty() {
                            assert!(send_result.is_err());
                        } else {
                            send_result.unwrap();
                            model.value = Some(value);
                        }
                    }
                    check_waiters(&mut waiters, &model);
                }
                WatchOp::SendNone => {
                    if let Some(tx) = sender.as_ref() {
                        let send_result = tx.send(None);
                        if receivers.is_empty() && waiters.is_empty() {
                            assert!(send_result.is_err());
                        } else {
                            send_result.unwrap();
                            model.value = None;
                        }
                    }
                    check_waiters(&mut waiters, &model);
                }
                WatchOp::CloneReceiver(idx) => {
                    if !receivers.is_empty() && receivers.len() < 6 {
                        let cloned = receivers[idx % receivers.len()].clone();
                        receivers.push(cloned);
                    }
                }
                WatchOp::DropReceiver(idx) => {
                    if !receivers.is_empty() {
                        let pos = idx % receivers.len();
                        receivers.remove(pos);
                    }
                }
                WatchOp::ReadImmediate(idx) => {
                    if !receivers.is_empty() {
                        let pos = idx % receivers.len();
                        let actual = receivers[pos]
                            .get_immediate()
                            .map(|result| result.map(|value| *value));
                        assert_result_matches(actual, model.expected_immediate());
                    }
                }
                WatchOp::ReadAsync(idx) => {
                    if !receivers.is_empty() {
                        let pos = idx % receivers.len();
                        if let Some(expected) = model.expected_immediate() {
                            let actual = receivers[pos]
                                .get()
                                .now_or_never()
                                .expect(
                                    "OptionalWatch::get remained pending despite observable state",
                                )
                                .map(|value| *value);
                            assert_result_matches(Some(actual), Some(expected));
                        } else {
                            assert!(receivers[pos].get().now_or_never().is_none());
                        }
                    }
                }
                WatchOp::SpawnWaiter(idx) => {
                    if !receivers.is_empty() && waiters.len() < 6 {
                        let pos = idx % receivers.len();
                        let mut waiter = PendingWaiter::spawn(receivers[pos].clone());
                        match (waiter.poll_now(), model.expected_immediate()) {
                            (Poll::Pending, None) => waiters.push(waiter),
                            (Poll::Ready(result), Some(expected)) => {
                                assert_result_matches(Some(result), Some(expected));
                            }
                            (Poll::Ready(result), None) => {
                                panic!("new waiter resolved while None: {result:?}");
                            }
                            (Poll::Pending, Some(expected)) => {
                                panic!("new waiter blocked despite {expected:?}");
                            }
                        }
                    }
                }
                WatchOp::DropSender => {
                    if sender.take().is_some() {
                        model.sender_open = false;
                    }
                    check_waiters(&mut waiters, &model);
                }
            }
        }

        for rx in &mut receivers {
            let actual = rx.get_immediate().map(|result| result.map(|value| *value));
            assert_result_matches(actual, model.expected_immediate());
        }
        if sender.take().is_some() {
            model.sender_open = false;
            check_waiters(&mut waiters, &model);
        }
        assert!(waiters.is_empty());
    }

    #[tokio::test]
    async fn optional_watch_finite_state_table() {
        tokio::task::unconstrained(async {
        #[derive(Clone, Copy, Debug)]
        enum Terminal {
            KeepOpen,
            DropSender,
        }

        for initial in [None, Some(10u16)] {
            for replacement in [None, Some(20u16), Some(30u16)] {
                for clear_then_recover in [false, true] {
                    for terminal in [Terminal::KeepOpen, Terminal::DropSender] {
                        let (tx, mut rx) = OptionalWatch::<u16>::new();
                        let mut tx = Some(tx);
                        let mut clone = rx.clone();

                        assert!(rx.get_immediate().is_none());
                        let mut waiter = Some(PendingWaiter::spawn(rx.clone()));
                        assert!(matches!(waiter.as_mut().unwrap().poll_now(), Poll::Pending));

                        if let Some(v) = initial {
                            tx.as_ref().unwrap().send(Some(v)).unwrap();
                            assert!(
                                matches!(waiter.take().unwrap().poll_now(), Poll::Ready(Ok(actual)) if actual == v)
                            );
                            assert_eq!(*rx.get_immediate().unwrap().unwrap(), v);
                            assert_eq!(*clone.get().await.unwrap(), v);
                        } else {
                            assert!(matches!(waiter.as_mut().unwrap().poll_now(), Poll::Pending));
                        }

                        tx.as_ref().unwrap().send(replacement).unwrap();
                        let mut expected = replacement;
                        match expected {
                            Some(v) => {
                                if let Some(mut pending) = waiter.take() {
                                    assert!(
                                        matches!(pending.poll_now(), Poll::Ready(Ok(actual)) if actual == v)
                                    );
                                }
                                assert_eq!(*rx.get_immediate().unwrap().unwrap(), v);
                                assert_eq!(*clone.get().await.unwrap(), v);
                            }
                            None => {
                                if let Some(pending) = waiter.as_mut() {
                                    assert!(matches!(pending.poll_now(), Poll::Pending));
                                }
                                assert!(rx.get_immediate().is_none());
                                assert!(clone.get().now_or_never().is_none());
                            }
                        }

                        if clear_then_recover {
                            tx.as_ref().unwrap().send(None).unwrap();
                            let mut recovery_waiter = PendingWaiter::spawn(clone.clone());
                            assert!(matches!(recovery_waiter.poll_now(), Poll::Pending));
                            tx.as_ref().unwrap().send(Some(99)).unwrap();
                            expected = Some(99);
                            if let Some(mut pending) = waiter.take() {
                                assert!(matches!(pending.poll_now(), Poll::Ready(Ok(99))));
                            }
                            assert!(matches!(recovery_waiter.poll_now(), Poll::Ready(Ok(99))));
                            assert_eq!(*rx.get().await.unwrap(), 99);
                        }

                        match terminal {
                            Terminal::KeepOpen => match expected {
                                Some(v) => assert_eq!(*rx.get().await.unwrap(), v),
                                None => {
                                    if let Some(pending) = waiter.as_mut() {
                                        assert!(matches!(pending.poll_now(), Poll::Pending));
                                    }
                                    assert!(rx.get_immediate().is_none());
                                }
                            },
                            Terminal::DropSender => {
                                drop(tx.take());
                                match expected {
                                    Some(v) => {
                                        assert_eq!(*rx.get_immediate().unwrap().unwrap(), v);
                                        assert_eq!(*clone.get().await.unwrap(), v);
                                    }
                                    None => {
                                        if let Some(mut pending) = waiter.take() {
                                            assert!(matches!(
                                                pending.poll_now(),
                                                Poll::Ready(Err(RecvError { .. }))
                                            ));
                                        }
                                        assert!(matches!(
                                            rx.get_immediate(),
                                            Some(Err(RecvError { .. }))
                                        ));
                                        assert!(matches!(clone.get().await, Err(RecvError { .. })));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        })
        .await;
    }

    proptest! {
        #![proptest_config(proptest_config(DEFAULT_CASES))]

        #[test]
        fn optional_watch_sequences_match_model(
            ops in prop::collection::vec(watch_op_strategy(), 1..=32)
        ) {
            block_on_current_thread(run_optional_watch_sequence(&ops));
        }
    }

    proptest! {
        #![proptest_config(proptest_config(EXTENDED_CASES))]

        #[test]
        #[ignore = "extended optional_watch state-machine exploration; run with --ignored"]
        fn optional_watch_sequences_match_model_extended(
            ops in prop::collection::vec(watch_op_strategy(), 1..=64)
        ) {
            block_on_current_thread(run_optional_watch_sequence(&ops));
        }
    }
}
