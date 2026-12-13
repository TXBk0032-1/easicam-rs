//! 保证异步 I/O 的状态在完成前位置稳定，且取消过程中不再创建 Rust 引用。

pub(crate) enum Submission {
    Complete(u32),
    Pending,
    Failed,
}

/// 调用方的提交函数只在系统接管请求时返回 Pending。等待失败、主动退出或
/// 回调展开时，先取消并等待内核归还缓冲区，再退出本作用域。
pub(crate) fn run<T>(
    mut operation: T,
    submit: impl FnOnce(*mut T) -> Submission,
    wait: impl FnOnce(*mut T) -> Option<u32>,
    cancel_and_wait: impl FnOnce(*mut T),
) -> Option<u32> {
    struct Pending<F: FnOnce()>(Option<F>);
    impl<F: FnOnce()> Drop for Pending<F> {
        fn drop(&mut self) {
            if let Some(cancel) = self.0.take() {
                cancel();
            }
        }
    }

    // 系统可能在等待或取消期间更新状态。始终传回提交时的同一个裸指针。
    let ptr = &raw mut operation;
    match submit(ptr) {
        Submission::Complete(count) => return Some(count),
        Submission::Failed => return None,
        Submission::Pending => {}
    }
    let mut pending = Pending(Some(|| cancel_and_wait(ptr)));
    let count = wait(ptr)?;
    pending.0 = None;
    Some(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn synchronous_requests_never_wait_or_cancel() {
        for (status, expected) in [
            (Submission::Complete(8), Some(8)),
            (Submission::Failed, None),
        ] {
            assert_eq!(
                run(0, |_| status, |_| unreachable!(), |_| unreachable!()),
                expected
            );
        }
    }

    #[test]
    fn completion_and_cancellation_keep_the_original_write_permission() {
        for complete in [true, false] {
            let submitted = Cell::new(std::ptr::null_mut::<usize>());
            let returned = Cell::new(false);
            let finish = |ptr| {
                assert_eq!(ptr, submitted.get());
                assert!(!returned.replace(true));
                // 模拟内核通过开始时保存的地址写回 OVERLAPPED.Internal。
                unsafe { submitted.get().write(0) };
            };
            let result = run(
                0x103usize,
                |ptr| {
                    submitted.set(ptr);
                    Submission::Pending
                },
                |ptr| {
                    complete.then(|| {
                        finish(ptr);
                        5
                    })
                },
                finish,
            );
            assert_eq!(result, complete.then_some(5));
            assert!(returned.get());
        }
    }

    #[test]
    fn unwinding_a_service_callback_drains_the_request() {
        let mut cancelled = false;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(
                0,
                |_| Submission::Pending,
                |_| panic!("服务回调失败"),
                |_| cancelled = true,
            )
        }));
        assert!(result.is_err());
        assert!(cancelled);
    }
}
