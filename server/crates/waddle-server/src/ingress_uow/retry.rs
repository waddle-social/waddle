use std::fmt;
use std::future::Future;
use std::time::Duration;

use crate::ingress_uow::IngressUowError;
pub use waddle_db::ingress_retry::{is_database_timeout, DatabaseCause, DbRetryClass};

/// The last retryable failure after all transaction attempts have been used.
#[derive(Debug)]
pub struct RetryExhausted<E> {
    pub attempts: usize,
    pub last_error: E,
}

impl<E: fmt::Display> fmt::Display for RetryExhausted<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "ingress transaction retries exhausted after {} attempts",
            self.attempts
        )
    }
}

impl<E: fmt::Debug + fmt::Display> std::error::Error for RetryExhausted<E> {}

/// Retry a whole ingress transaction after serialization failures, deadlocks,
/// or SQLite BUSY/LOCKED failures.
///
/// `operation` must open a new transaction every time it is invoked; the
/// helper deliberately knows nothing about transactions so stale locks and
/// aborted PostgreSQL transaction state cannot cross attempts.
pub async fn run_with_retry<T, F, Fut>(
    attempts: usize,
    mut operation: F,
) -> Result<T, RetryExhausted<IngressUowError>>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, IngressUowError>>,
{
    assert!(attempts > 0, "retry attempts must be non-zero");
    let mut delay = Duration::from_millis(2);
    for attempt in 1..=attempts {
        match operation().await {
            Ok(value) => return Ok(value),
            Err(error) if error.retry_class().is_retryable() && attempt < attempts => {
                let ceiling = delay.saturating_mul(3).min(Duration::from_millis(50));
                let ceiling_ms = u64::try_from(ceiling.as_millis()).unwrap_or(50);
                let delay_ms = rand::random_range(2..=ceiling_ms.max(2));
                delay = Duration::from_millis(delay_ms);
                tokio::time::sleep(delay).await;
            }
            Err(last_error) => {
                return Err(RetryExhausted {
                    attempts: attempt,
                    last_error,
                });
            }
        }
    }
    unreachable!("non-zero attempts return from the loop")
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[tokio::test]
    async fn retries_only_sanitized_retryable_database_classes() {
        let attempts = AtomicUsize::new(0);
        let result = run_with_retry(5, || {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst);
            async move {
                if attempt < 2 {
                    Err(IngressUowError::Database {
                        retry_class: DbRetryClass::SerializationFailure,
                        cause: None,
                    })
                } else {
                    Ok(42_u8)
                }
            }
        })
        .await;
        assert_eq!(result.expect("retryable operation succeeds"), 42);
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn stops_at_the_first_non_retryable_failure() {
        let attempts = AtomicUsize::new(0);
        let result = run_with_retry(5, || {
            attempts.fetch_add(1, Ordering::SeqCst);
            async {
                Err::<(), _>(IngressUowError::Database {
                    retry_class: DbRetryClass::NotRetryable,
                    cause: None,
                })
            }
        })
        .await;
        assert!(matches!(
            result,
            Err(RetryExhausted {
                attempts: 1,
                last_error: IngressUowError::Database {
                    retry_class: DbRetryClass::NotRetryable,
                    cause: None
                }
            })
        ));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn execution_deadline_cancels_sqlite_retry_backoff() {
        let attempts = AtomicUsize::new(0);
        let result = tokio::time::timeout(
            Duration::from_millis(1),
            run_with_retry(5, || {
                attempts.fetch_add(1, Ordering::SeqCst);
                async {
                    Err::<(), _>(IngressUowError::Database {
                        retry_class: DbRetryClass::SqliteContention,
                        cause: None,
                    })
                }
            }),
        )
        .await;
        assert!(result.is_err(), "the existing execution deadline must win");
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn reports_typed_exhaustion_after_all_five_retryable_attempts() {
        let attempts = AtomicUsize::new(0);
        let result = run_with_retry(5, || {
            attempts.fetch_add(1, Ordering::SeqCst);
            async {
                Err::<(), _>(IngressUowError::Database {
                    retry_class: DbRetryClass::SerializationFailure,
                    cause: None,
                })
            }
        })
        .await;
        assert!(matches!(
            result,
            Err(RetryExhausted {
                attempts: 5,
                last_error: IngressUowError::Database {
                    retry_class: DbRetryClass::SerializationFailure,
                    cause: None
                }
            })
        ));
        assert_eq!(attempts.load(Ordering::SeqCst), 5);
    }
}
