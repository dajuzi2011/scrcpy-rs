//! 极简常驻线程池（零依赖）。
//!
//! 为什么需要它：色彩转换和画面缩放都是「把帧切成几段并行处理」。
//! 之前用 `std::thread::scope` 每帧现建线程（转换 8 个 + 缩放 4 个），
//! 实测在 Windows 上每个短命线程光创建、调度、缓存变冷就要约 0.9 ms CPU，
//! 一帧白白多花 10 ms 以上。线程常驻之后这部分开销消失。
//!
//! 用法与 `std::thread::scope` 一致，任务可以直接借用栈上的数据：
//!
//! ```ignore
//! pool::scope(|s| {
//!     s.spawn(|| { /* 借用外层的 &mut [u32] */ });
//! });
//! // 走到这里时本次提交的任务都已完成
//! ```

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

type Job = Box<dyn FnOnce() + Send + 'static>;

struct Queue {
    jobs: Mutex<VecDeque<Job>>,
    /// 有新任务时唤醒 worker
    cv: Condvar,
}

struct Pool {
    queue: Arc<Queue>,
    workers: Vec<std::thread::JoinHandle<()>>,
}

/// 本次 `scope` 还剩多少个任务没跑完
struct Completion {
    left: Mutex<usize>,
    done: Condvar,
}

impl Completion {
    fn finish(&self) {
        let mut left = self.left.lock().unwrap();
        *left -= 1;
        if *left == 0 {
            self.done.notify_all();
        }
    }
}

/// 保证任务无论正常结束还是 panic，都会给作用域「销账」，
/// 否则 `scope` 会一直等到天荒地老
struct FinishOnDrop(Arc<Completion>);

impl Drop for FinishOnDrop {
    fn drop(&mut self) {
        self.0.finish();
    }
}

/// 任务作用域：任务可以借用 `'scope` 内的数据
pub struct Scope<'scope, 'env: 'scope> {
    completion: Arc<Completion>,
    jobs: RefCell<Vec<Job>>,
    _scope: std::marker::PhantomData<&'scope ()>,
    _env: std::marker::PhantomData<&'env mut &'env ()>,
}

fn worker_loop(queue: Arc<Queue>) {
    loop {
        let job = {
            let mut guard = match queue.jobs.lock() {
                Ok(g) => g,
                Err(_) => return, // 锁被毒化：池已不可用
            };
            loop {
                if let Some(job) = guard.pop_front() {
                    break job;
                }
                guard = match queue.cv.wait(guard) {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
        };
        // 任务 panic 不能让 worker 线程跟着死掉（池会越用越小）
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
    }
}

fn pool() -> &'static Pool {
    static POOL: OnceLock<Pool> = OnceLock::new();
    POOL.get_or_init(|| {
        // 色彩转换（解码线程）和画面缩放（UI 线程）共用一个池。
        // 最多 8 个：再多只是增加调度和缓存失效的开销
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 8);
        let queue = Arc::new(Queue {
            jobs: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
        });
        let workers = (0..threads)
            .map(|_| {
                let q = Arc::clone(&queue);
                std::thread::spawn(move || worker_loop(q))
            })
            .collect();
        Pool { queue, workers }
    })
}

/// 池里的线程数（调用方据此决定把工作切成几段）
pub fn threads() -> usize {
    pool().workers.len()
}

/// 在线程池上并行执行若干任务，全部完成后才返回。
/// 作用域内创建的任务可以借用作用域之外的栈数据。
pub fn scope<'env, R, F>(f: F) -> R
where
    F: for<'scope> FnOnce(&Scope<'scope, 'env>) -> R,
{
    let pool = pool();
    let scope = Scope {
        completion: Arc::new(Completion {
            left: Mutex::new(0),
            done: Condvar::new(),
        }),
        jobs: RefCell::new(Vec::new()),
        _scope: std::marker::PhantomData,
        _env: std::marker::PhantomData,
    };
    let ret = f(&scope);
    let jobs = scope.jobs.into_inner();
    let n = jobs.len();
    if n == 0 {
        return ret;
    }
    *scope.completion.left.lock().unwrap() = n;
    {
        let mut guard = pool.queue.jobs.lock().unwrap();
        for j in jobs {
            guard.push_back(j);
        }
    }
    // 每次唤醒一个 worker；后醒的会接着取下一个任务，所以不必逐个任务通知
    for _ in 0..n.min(pool.workers.len()) {
        pool.queue.cv.notify_one();
    }
    let left = scope.completion.left.lock().unwrap();
    if *left > 0 {
        let _guard = scope.completion.done.wait_while(left, |l| *l > 0);
    }
    ret
}

impl<'scope, 'env: 'scope> Scope<'scope, 'env> {
    /// 提交一个任务。任务可以借用 `'scope` 内的数据。
    pub fn spawn<F>(&self, f: F)
    where
        F: FnOnce() + Send + 'scope,
    {
        let completion = Arc::clone(&self.completion);
        // SAFETY: `scope` 在所有任务执行完之后才返回，而 `'scope` 覆盖到那之后，
        // 所以把借用延长到 `'static` 是安全的（与 std::thread::scope 的实现思路相同）。
        let job: Job = unsafe {
            std::mem::transmute::<Box<dyn FnOnce() + Send + 'scope>, Job>(Box::new(move || {
                let _guard = FinishOnDrop(completion);
                f();
            }))
        };
        self.jobs.borrow_mut().push(job);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn scope_joins_all_tasks() {
        let data = vec![0u32; 1000];
        let mut out = vec![0u32; 1000];
        scope(|s| {
            for chunk in out.chunks_mut(100) {
                let src = &data[..];
                s.spawn(move || {
                    for (o, v) in chunk.iter_mut().zip(src) {
                        *o = v + 1;
                    }
                });
            }
        });
        assert!(out.iter().all(|&v| v == 1));
    }

    #[test]
    fn nested_and_concurrent_scopes() {
        let handles: Vec<_> = (0..4)
            .map(|_| std::thread::spawn(|| {
                let total = AtomicUsize::new(0);
                scope(|s| {
                    for i in 0..32 {
                        let t = &total;
                        s.spawn(move || {
                            t.fetch_add(i, Ordering::Relaxed);
                        });
                    }
                });
                total.load(Ordering::Relaxed)
            }))
            .collect();
        for h in handles {
            assert_eq!(h.join().unwrap(), (0..32).sum::<usize>());
        }
    }
}
