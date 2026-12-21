// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
use std::rc::Rc;

use futures::Future;
use rustix::thread::sched_getcpu;
use rustix_uring::Errno;

use crate::{
    Completion, CompletionState, OwnedFd, RuntimeHandle,
    configuration::{BusyPoll, Configuration, ExitBehavior},
    task::{Task, TaskState},
    task_ref::create_waker,
    task_state_cell::TaskStateCellRef,
    timer::Timer,
    tracing::Events,
};

fn poll_task(task: Rc<Task>, mut task_state: TaskStateCellRef<'_>) -> TaskStateCellRef<'_> {
    if task.lifecycle.is_complete() {
        // A running task could get "woken" while running, and then complete without
        // suspending.  In that case we should not repoll the task as it has nothing
        // to do.
        // This stale queue entry may hold the last reference to the result.
        task_state.completed_tasks.push_back(task);
        return task_state;
    }

    let activity_id = task.activity_id.get();
    let tag = task.tag.get();
    let start_time = Timer::ticks();

    task_state.current_task = Some(task.clone());

    // We drop task_state here so that there is no mutable reference to it during
    // the Future::poll call. This will allow the poll implementation to call back
    // into functions in operations.rs that may need to borrow task_state. We will
    // reborrow immediately after the poll call.
    let task_state_ref = task_state.into_inner();

    let waker = create_waker(task.clone());
    let mut context = std::task::Context::from_waker(&waker);
    let complete = task.lifecycle.poll(&mut context).is_ready();

    let mut task_state = if complete {
        TaskState::complete_task(task_state_ref, &task)
    } else {
        // A task keeps its priority only until it returns Pending, even on a self-wake.
        task.high_priority.set(false);
        task_state_ref.borrow_mut()
    };

    task_state.current_task = None;

    task_state.write_event(
        task.task_index,
        Events::TaskRunEnd {
            action: task.lifecycle.state() as u8,
            complete,
            tag,
            start_time,
            activity_id,
            cpu: sched_getcpu() as u16,
        },
    );

    task_state
}

struct RingEventTraceInfo {
    start_time: u64,
    ring_tag: u32,
    submissions: u64,
    in_flight_io: u64,
    want: bool,
    iopoll: bool,
}

fn process_completions(
    mut task_state: TaskStateCellRef<'_>,
    trace_info: RingEventTraceInfo,
) -> TaskStateCellRef<'_> {
    let RingEventTraceInfo {
        start_time,
        ring_tag,
        submissions,
        in_flight_io,
        want,
        iopoll,
    } = trace_info;
    let completions_hint = task_state.get_completion_count(iopoll) as u64;

    if want || submissions > 0 || completions_hint > 0 {
        // Only trace ring events if they will wait for I/O
        task_state.trace_buffer.write_event(
            None,
            Events::RingEnterEnd {
                task_count: task_state.task_count as u32,
                tag: ring_tag,
                submissions,
                completions: completions_hint,
                in_flight_io,
                iopoll,
                want,
                start_time,
            },
        );
    }

    let mut completions = 0;
    while let Some(cqe) = task_state.get_next_cqe(iopoll) {
        match cqe.user_data().u64_() {
            crate::remote_event::MSG_RING_TOKEN => {
                // A remote message does not retire a locally submitted SQE.
                cqe.result().expect("remote event message failed");
                continue;
            }
            crate::remote_event::EVENTFD_TOKEN => {
                cqe.result().expect("remote event poll failed");
                task_state.remote_events.as_ref().unwrap().drain_eventfd();
                completions += 1;
                continue;
            }
            _ => {}
        }
        completions += 1;
        if task_state.complete_peer_send(cqe.user_data().u64_()) {
            continue;
        }
        // SAFETY: there was one Rc::into_raw when the SQE was successfully
        // submitted and there will be one resulting CQE where we reconstitute
        // the Rc. When a timeout is used, there is a compensating
        // Rc::increment_strong_count() so the second CQE used for the timeout
        // will hold a pointer to an Rc<> with a remaining ref count of 1,
        // which is then still safe here.
        let user_data_ptr = cqe.user_data().ptr();
        // if user_data is None, then this is a timeout completion, we need to skip it
        if user_data_ptr.is_null() {
            // This is a timeout completion, we need to skip it
            continue;
        }
        let pool_handle = unsafe { Rc::from_raw(user_data_ptr as *mut Completion) };

        let mut result: Result<u32, Errno> = cqe.result();

        let task_state_mut = &mut *task_state;
        let trace = &mut task_state_mut.trace_buffer;

        let waker = pool_handle.state.use_mut(|state| match state {
            CompletionState::Idle { .. } => {
                panic!("You can't get a completion for an entry that is not submitted")
            }
            CompletionState::Submitted {
                canceled,
                activity_id,
                tag,
                ..
            } => {
                if result == Err(Errno::CANCELED) && !*canceled {
                    result = Err(Errno::TIME);
                }

                trace.write_event(
                    Some(pool_handle.task_index),
                    Events::IoEnd {
                        result: match result {
                            Ok(_) => 0,
                            Err(e) => e.raw_os_error(),
                        },
                        tag: *tag,
                        activity_id: *activity_id,
                    },
                );

                let completed = CompletionState::Completed {
                    result,
                    #[cfg(feature = "io_uring_cmd")]
                    big_cqe: *cqe.big_cqe(),
                };
                // Move the waker out without invoking its clone or drop callbacks.
                let CompletionState::Submitted { waker, .. } = std::mem::replace(state, completed)
                else {
                    unreachable!()
                };
                waker
            }
            CompletionState::Terminated | CompletionState::Completed { .. } => {
                panic!("You can't get a completion twice")
            }
        });

        task_state.return_completion(pool_handle);

        // Drop and re-borrow task_state so that wake_by_ref has the option
        // to access it via thread local storage.
        let task_state_ref = task_state.into_inner();
        waker.wake();
        task_state = task_state_ref.borrow_mut();
    }

    if iopoll {
        task_state.stats.decrement_in_flight_io_poll(completions);
    } else {
        task_state.stats.decrement_in_flight_io(completions);
    }
    task_state
}

pub(crate) fn submit_and_complete_io_all(
    mut task_state: TaskStateCellRef<'_>,
    busy_poll: bool,
) -> TaskStateCellRef<'_> {
    task_state = submit_and_complete_io(task_state, busy_poll, true);
    submit_and_complete_io(task_state, busy_poll, false)
}

fn drop_completed_tasks(mut task_state: TaskStateCellRef<'_>) -> TaskStateCellRef<'_> {
    // Result destructors can borrow TaskState and make other tasks runnable.
    if !task_state.completed_tasks.is_empty() {
        let mut completed_tasks = std::mem::take(&mut task_state.completed_tasks);
        (task_state, ()) = task_state.with_borrow_released(|| completed_tasks.clear());
        // Reuse the queue's allocation on the next pass.
        task_state.completed_tasks = completed_tasks;
    }

    task_state
}

/// Submit new IOs to the kernel and wait for completion events to occur if
/// there are no ready tasks to run in the meantime. This is called from the
/// heart of the event loop to pass incoming IOs to the kernel and extract
/// completed IOs from the kernel (after this call the completions are in the
/// completion queue ring buffer)
///
/// Returns the tag for tracing purposes.
pub(crate) fn submit_and_complete_io(
    mut task_state: TaskStateCellRef<'_>,
    busy_poll: bool,
    iopoll: bool,
) -> TaskStateCellRef<'_> {
    let tracing_info = {
        let any_ready = task_state.any_ready();
        let ring_tag = task_state.get_next_tag();
        let task_state = &mut *task_state;
        let stats = &task_state.stats;
        let in_flight_io_poll = stats.in_flight_io_poll.get();
        let enter_stats_wait = &mut task_state.enter_stats_wait;
        let enter_stats = &mut task_state.enter_stats;
        let ring = &mut task_state.ring;
        let ring_poll = &mut task_state.ring_poll;
        let ring = if iopoll { ring_poll } else { ring };

        if iopoll && in_flight_io_poll == 0 {
            // nothing to add, nothing in flight, just return
            None
        } else {
            let start_time = crate::timer::Timer::ticks();

            // If there are pending tasks to be executed, we do not want to block
            // in the kernel waiting IO completions. Instead, we want to pull new
            // completions out of the kernel and then process the ready tasks along
            // with the new completions and tasks woken up by those completions
            let (want, enter_stats) = if busy_poll
                || ring.has_saved_completion()
                || iopoll
                || any_ready
                || in_flight_io_poll > 0
                || task_state
                    .remote_events
                    .as_ref()
                    .is_some_and(|events| !events.prepare_sleep(ring, stats))
            {
                (0, enter_stats)
            } else {
                (1, enter_stats_wait)
            };

            let submissions = if ring.should_enter(want) {
                enter_stats.start();
                let submissions = ring.submit_and_wait(want);
                enter_stats.stop();
                submissions
            } else {
                0
            };

            // do not double count the submissions
            let submissions = submissions as u64;
            let in_flight_io = if iopoll {
                in_flight_io_poll
            } else {
                stats.in_flight_io.get()
            } - submissions;

            Some(RingEventTraceInfo {
                start_time,
                submissions,
                want: want > 0,
                in_flight_io,
                ring_tag,
                iopoll,
            })
        }
    };

    if !iopoll
        && let Some(events) = &task_state.remote_events
        && let Some(dirty) = events.finish_enter()
    {
        let events = events.clone();
        let cell = task_state.into_inner();
        events.dispatch(dirty);
        task_state = cell.borrow_mut();
    }

    if let Some(tracing_info) = tracing_info {
        task_state = process_completions(task_state, tracing_info);
    }

    task_state
}

pub struct Runtime {
    busy_poll: BusyPoll,
    exit_behavior: ExitBehavior,
    server_pipe: OwnedFd,
    client_pipe: OwnedFd,
    // Runtime is bound to a single thread and must not be sent across threads.
    // io_uring submission/completion queues, TaskState, and virtual clocks are
    // all thread-local resources.
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Runtime {
    pub fn new(thread_index: u8, configuration: Configuration) -> Self {
        let Configuration {
            trace_buffer_manager,
            busy_poll,
            exit_behavior,
        } = configuration;
        let mut task_state = TaskState::get();
        task_state.trace_buffer.thread_idx = thread_index;
        task_state.trace_buffer.trace_configuration = trace_buffer_manager;
        let (server_pipe, client_pipe) = crate::pipe::bipipe();
        Self {
            busy_poll,
            exit_behavior,
            server_pipe,
            client_pipe,
            _not_send: std::marker::PhantomData,
        }
    }

    pub fn get_handle(&self) -> RuntimeHandle {
        RuntimeHandle::new(self.client_pipe.try_clone().unwrap())
    }

    /// Runs the given future until completion.
    /// Returns None if shutdown_loop() is called.
    /// Returns Some(Err) if the future panics.
    /// Returns Some(Ok(Fut::Output)) if the future completes successfully.
    pub fn block_on<Fut>(
        &mut self,
        main: Fut,
    ) -> Option<Result<Fut::Output, Box<dyn std::any::Any + Send + 'static>>>
    where
        Fut: Future + 'static,
    {
        let mut task_state = TaskState::get();
        let wake_issuer = task_state.install_wake_issuer();

        // Set a new activity_id for each uringruntime thread
        let activity_id = uuid::Uuid::new_v4();
        let tenant_id = uuid::Uuid::nil();

        let task = {
            let client_pipe = self.client_pipe.try_clone().unwrap();
            task_state.schedule_new(
                async move {
                    let runtime_handle = RuntimeHandle::new(client_pipe);
                    let _scope = scopeguard::guard((), |_| runtime_handle.close_sync());
                    main.await
                },
                activity_id,
                tenant_id,
            )
        };

        crate::runtime_handle::schedule_runtime_server(
            self.server_pipe.try_clone().unwrap(),
            &mut task_state,
            activity_id,
            tenant_id,
        );

        // A destructor can panic during cancellation. Release the loop's borrow
        // and tear down pending I/O before propagating that panic to the caller.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.run_loop(task_state, &task);
            task.lifecycle.result()
        }));
        drop(wake_issuer);
        Self::shutdown();
        outcome.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }

    fn run_loop(&self, mut task_state: TaskStateCellRef<'_>, task: &Task) {
        let (mut cool_down_time, poll_duration_ticks) = match self.busy_poll {
            BusyPoll::Never => (0, None),
            BusyPoll::Always => (0, None),
            BusyPoll::Until(duration) => {
                let poll_duration_ticks = duration.as_micros() as u64 * Timer::ticks_per_us();
                (
                    Timer::ticks() + poll_duration_ticks,
                    Some(poll_duration_ticks),
                )
            }
        };

        // Bail out once all tasks complete or if shutdown() is called which sets keep_running to false
        #[cfg(feature = "virtual-clock")]
        let mut idle_advance_active = true; // optimistic: try callback on first iteration
        while task_state.keep_running {
            let should_exit = match self.exit_behavior {
                ExitBehavior::WhenEmpty => task_state.get_task_count() == 0,
                ExitBehavior::WhenMainTaskCompletes => task.lifecycle.is_complete(),
            };
            if should_exit {
                break;
            }
            // do not busy poll if the cool down time has elapsed
            let busy_poll = match self.busy_poll {
                BusyPoll::Never => false,
                BusyPoll::Always => true,
                BusyPoll::Until(_) => Timer::ticks() <= cool_down_time,
            };

            // When virtual clock is active, don't block in submit_and_wait
            // if there are idle advance callbacks to try OR self-woken tasks in
            // the fill list (e.g., from yield-once cooperative scheduling).
            // Without this, submit_and_wait(1) blocks on io_uring forever
            // since self-wakeups don't produce io_uring CQEs.
            // idle_advance_active prevents spinning: cleared when the callback
            // returns None/ZERO, reset when tasks are polled (which may register
            // new timers, giving the callback something to advance to).
            #[cfg(feature = "virtual-clock")]
            let busy_poll = busy_poll
                || (task_state.clock.is_some()
                    && (task_state.any_ready()
                        || (idle_advance_active
                            && task_state
                                .clock
                                .as_ref()
                                .is_some_and(|c| c.has_idle_advance_fn()))));

            task_state = crate::runtime::submit_and_complete_io_all(task_state, busy_poll);
            task_state.prepare_cohort();

            #[cfg(feature = "virtual-clock")]
            let mut polled_any = false;
            while let Some(task) = task_state.get_ready() {
                task_state = poll_task(task, task_state);
                #[cfg(feature = "virtual-clock")]
                {
                    polled_any = true;
                }

                if let Some(poll_duration_ticks) = poll_duration_ticks {
                    // if we polled a task, then reset the cool down time.  Any I/O completion
                    // will wake a task, so this is an adequate proxy for I/O completion activity.
                    cool_down_time = Timer::ticks() + poll_duration_ticks;
                }
            }

            // Release detached results before advancing time or sleeping for I/O.
            task_state = drop_completed_tasks(task_state);

            // If tasks were polled, they may have registered new timers —
            // the callback might have something to advance to now.
            #[cfg(feature = "virtual-clock")]
            if polled_any {
                idle_advance_active = true;
            }

            // When the runtime is idle (no tasks ready) and an idle advance
            // callback is installed, invoke it to determine how far to advance.
            // Re-entrancy: extract callback, release TaskState borrow, invoke,
            // re-borrow, restore callback, then advance and wake if needed.
            #[cfg(feature = "virtual-clock")]
            if idle_advance_active
                && task_state
                    .clock
                    .as_ref()
                    .is_some_and(|c| c.has_idle_advance_fn())
                && task_state.is_idle()
            {
                let generation = task_state.clock_generation;
                let (mut cb, now, next_deadline) = {
                    let clock = task_state.clock.as_mut().unwrap();
                    let cb = clock.take_idle_advance_fn().unwrap();
                    let now = clock.now();
                    let next = clock.next_deadline();
                    (cb, now, next)
                };
                let advance_duration;
                (task_state, advance_duration) =
                    task_state.with_borrow_released(|| cb(now, next_deadline));

                // A callback that replaced the clock belongs to the old one.
                let retired = if task_state.clock_generation == generation
                    && let Some(clock) = task_state.clock.as_mut()
                {
                    clock.restore_idle_advance_fn(cb)
                } else {
                    Some(cb)
                };
                let idle_callback_retired = retired.is_some();
                if let Some(retired) = retired {
                    (task_state, ()) = task_state.with_borrow_released(|| drop(retired));
                }

                // Check again after dropping the callback. Its captures can
                // replace the clock even when the callback itself did not.
                if task_state.clock_generation == generation
                    && let Some(dur) = advance_duration.filter(|d| !d.is_zero())
                {
                    // The callback or its captures may have published work.
                    // Dispatch it before asking for a fresh advance duration.
                    if !task_state.is_idle() {
                        continue;
                    }
                    let Some(clock) = task_state.clock.as_mut() else {
                        continue;
                    };
                    let (_, wakers) = clock.advance(dur);
                    (task_state, ()) = task_state.with_borrow_released(|| {
                        for w in wakers {
                            w.wake();
                        }
                    });
                    idle_advance_active = true;
                    continue;
                }
                // Don't spin on a callback that returned None or zero. Its
                // destructor may have installed a new clock and callback.
                idle_advance_active = idle_callback_retired
                    && task_state
                        .clock
                        .as_ref()
                        .is_some_and(|c| c.has_idle_advance_fn());
            }
        }

        task_state.enter_stats.report("enter_stats     ");
        task_state.enter_stats_wait.report("enter_stats_wait");
    }

    fn shutdown() {
        // Drop pending futures while the rings can still cancel and drain I/O.
        // Surviving handles retain a shutdown error instead of a live future.
        let mut task_state = TaskState::get();

        // Destructors can spawn tasks. Give them the same shutdown result
        // in the next batch without ever returning to the polling loop.
        loop {
            // An idle callback can own a task result with pending I/O. Its
            // destructor can install another callback or spawn another task.
            #[cfg(feature = "virtual-clock")]
            if let Some(callback) = task_state
                .clock
                .as_mut()
                .and_then(|clock| clock.take_idle_advance_fn())
            {
                drop(task_state);
                drop(callback);
                task_state = TaskState::get();
                continue;
            }
            if task_state.tasks.is_empty() {
                break;
            }
            let tasks = std::mem::take(&mut task_state.tasks);
            drop(task_state);
            for (_, other_task) in tasks.iter() {
                // Attribute I/O cancellation to its task. A destructor panic
                // unwinds the runtime, but must not leave current_task set.
                TaskState::get().current_task = Some(other_task.clone());
                let _restore_current_task = scopeguard::guard((), |_| {
                    TaskState::get().current_task = None;
                });

                other_task.lifecycle.shutdown();
                other_task.joining_tasks.wake_all();
            }
            drop(tasks);
            task_state = TaskState::get();
        }

        // Release the borrow before dropping the old state. Destructors can
        // re-enter TaskState::get().
        let old_state = std::mem::take(&mut *task_state);
        // A retained sleep can outlive this run and drop during the next one.
        #[cfg(feature = "virtual-clock")]
        {
            task_state.clock_generation = old_state.clock_generation;
        }
        drop(task_state);
        drop(old_state);
    }
}

#[cfg(test)]
mod test {
    use std::rc::Rc;

    use crate::{AsyncEvent, Errno, TaskHandleError, configuration::BusyPoll, operations};

    #[cfg(feature = "virtual-clock")]
    #[crate::test]
    async fn remote_wake_precedes_idle_advance() {
        use std::time::Duration;

        operations::virtual_clock_enable(true);
        operations::virtual_clock_set_idle_advance(|_, _| Some(Duration::from_secs(1)));
        let start = operations::virtual_clock_now();
        let (tx, mut rx) = operations::remote_event();
        drop(operations::spawn_task(async move { tx.notify().unwrap() }));
        rx.wait().await.unwrap();
        assert_eq!(operations::virtual_clock_now(), start);
        operations::virtual_clock_enable(false);
    }

    #[crate::test]
    async fn retained_waker_does_not_keep_detached_result_alive() {
        use std::cell::Cell;

        for detach_first in [true, false] {
            let saved = Rc::new(Cell::new(None));
            let slot = saved.clone();
            let (tx, mut rx) = operations::remote_event();
            let task = operations::spawn_task(async move {
                std::future::poll_fn(|cx| {
                    slot.set(Some(cx.waker().clone()));
                    std::task::Poll::Ready(())
                })
                .await;
                tx
            });
            if !detach_first {
                task.wait().await.unwrap();
            }
            drop(task);
            operations::yield_io().await;
            assert!(matches!(
                futures::poll!(std::pin::pin!(rx.wait())),
                std::task::Poll::Ready(Err(_))
            ));
            saved.take().unwrap().wake();
        }
    }

    #[test]
    fn shutdown_drops_tasks_spawned_by_destructors_without_polling() {
        use std::cell::Cell;

        let configuration = crate::Configuration::new()
            .set_exit_behavior(crate::configuration::ExitBehavior::WhenMainTaskCompletes);
        let spawned = Rc::new(Cell::new(None));
        let polled = Rc::new(Cell::new(false));
        let dropped = Rc::new(Cell::new(false));
        let slot = spawned.clone();
        let ran = polled.clone();
        let finished = dropped.clone();
        crate::run_with_configuration(
            0,
            async move {
                let guard = scopeguard::guard((), move |_| {
                    let child_guard = scopeguard::guard((), move |_| finished.set(true));
                    slot.set(Some(operations::spawn_task(async move {
                        let _guard = child_guard;
                        ran.set(true);
                        std::future::pending::<()>().await;
                    })));
                });
                drop(operations::spawn_task(async move {
                    let _guard = guard;
                    std::future::pending::<()>().await;
                }));
            },
            configuration,
        )
        .unwrap()
        .unwrap();

        let child = spawned.take().unwrap();
        assert!(!polled.get());
        assert!(dropped.get());
        assert!(child.is_complete());
        crate::run(0, async move {
            let Err(TaskHandleError::Panic(payload)) = child.await else {
                panic!("expected shutdown error");
            };
            assert_eq!(
                payload.downcast_ref::<&str>(),
                Some(&"task aborted: runtime shutdown while I/O or wait was pending")
            );
        })
        .unwrap()
        .unwrap();
    }

    #[test]
    fn abort_cleanup_panic_unwinds_the_runtime() {
        let panic = std::panic::catch_unwind(|| {
            let _ = crate::run(0, async {
                let (started, ready) = futures::channel::oneshot::channel();
                let child = operations::spawn_task(async move {
                    let _guard = scopeguard::guard((), |_| panic!("panic during abort cleanup"));
                    started.send(()).unwrap();
                    std::future::pending::<()>().await;
                });
                ready.await.unwrap();
                child.abort();
                let _ = child.await;
            });
        })
        .unwrap_err();
        assert_eq!(
            *panic.downcast::<&str>().unwrap(),
            "panic during abort cleanup"
        );
        assert_eq!(super::TaskState::get().get_task_count(), 0);
        assert!(super::TaskState::get().current_task.is_none());
        assert_eq!(crate::run(0, async { 42 }).unwrap().unwrap(), 42);
    }

    #[crate::test]
    async fn self_abort_finishes_at_the_poll_boundary() {
        for wake_first in [false, true] {
            let handle = Rc::new(std::cell::OnceCell::<operations::TaskHandle<u32>>::new());
            let own_handle = handle.clone();
            let (returned, check_return) = futures::channel::oneshot::channel();
            let child = operations::spawn_task(async move {
                if wake_first {
                    std::future::poll_fn(|cx| {
                        cx.waker().wake_by_ref();
                        std::task::Poll::Ready(())
                    })
                    .await;
                }
                own_handle.get().unwrap().abort();
                returned.send(()).unwrap();
                if !wake_first {
                    std::future::pending::<()>().await;
                }
                42
            });
            assert!(handle.set(child).is_ok());
            check_return
                .await
                .expect("abort must not unwind the running task");
            let child = Rc::into_inner(handle).unwrap().into_inner().unwrap();
            let Err(TaskHandleError::Panic(payload)) = child.await else {
                panic!("self-abort must override the poll result");
            };
            assert_eq!(*payload.downcast::<&str>().unwrap(), "Task aborted");
        }
    }

    #[test]
    fn shutdown_completes_surviving_handles() {
        use futures::{FutureExt, future::FusedFuture};
        use std::{
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
            task::{Context, Wake, Waker},
        };

        #[derive(Default)]
        struct WakeCount(AtomicUsize);

        impl Wake for WakeCount {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let configuration = crate::Configuration::new()
            .set_exit_behavior(crate::configuration::ExitBehavior::WhenMainTaskCompletes);
        let handles = crate::run_with_configuration(
            0,
            async {
                let aborted = operations::spawn_task(std::future::pending::<()>());
                let pending = operations::spawn_task(std::future::pending::<()>());
                operations::yield_io().await;
                let handles = [aborted, pending].map(|handle| {
                    let mut handle = Box::pin(handle);
                    let count = Arc::new(WakeCount::default());
                    let waker = Waker::from(count.clone());
                    assert!(
                        handle
                            .poll_unpin(&mut Context::from_waker(&waker))
                            .is_pending()
                    );
                    (handle, count)
                });
                handles[0].0.abort();
                for (_, count) in &handles {
                    assert_eq!(count.0.load(Ordering::Relaxed), 0);
                }
                handles
            },
            configuration,
        )
        .unwrap()
        .unwrap();
        crate::run(0, async move {
            for ((mut handle, count), expected) in handles.into_iter().zip([
                "Task aborted",
                "task aborted: runtime shutdown while I/O or wait was pending",
            ]) {
                assert_eq!(count.0.load(Ordering::Relaxed), 1);
                assert!(handle.is_complete());
                let Err(TaskHandleError::Panic(payload)) = handle.as_mut().await else {
                    panic!("expected shutdown error");
                };
                assert_eq!(payload.downcast_ref::<&str>(), Some(&expected));
                assert!(handle.is_terminated());
            }
        })
        .unwrap()
        .unwrap();
    }

    #[cfg(feature = "virtual-clock")]
    #[crate::test]
    async fn retiring_idle_callback_drops_scoped_io_without_a_current_task() {
        let (fd, _peer) = crate::pipe::bipipe();
        let read = operations::io_scope(async move || {
            let mut buf = [0; 1];
            operations::read(&fd, &mut buf).await
        });
        // The ready branch leaves the pending scope in the task's result.
        let task = operations::spawn_task(futures::future::select(
            Box::pin(read),
            std::future::ready(()),
        ));
        task.wait().await.unwrap();

        let ready = Rc::new(AsyncEvent::new());
        let wake = ready.clone();
        operations::virtual_clock_enable(true);
        operations::virtual_clock_set_idle_advance(move |_, _| {
            let _ = &task;
            operations::virtual_clock_clear_idle_advance();
            wake.set();
            None
        });
        ready.wait().await.unwrap();
        operations::virtual_clock_enable(false);
    }

    #[cfg(feature = "virtual-clock")]
    #[crate::test]
    async fn retired_idle_callbacks_can_reenter_the_runtime() {
        use std::cell::Cell;

        operations::virtual_clock_enable(true);
        for retire in [
            operations::virtual_clock_clear_idle_advance as fn(),
            || operations::virtual_clock_set_idle_advance(|_, _| None),
            || operations::virtual_clock_enable(false),
        ] {
            let dropped = Rc::new(Cell::new(false));
            let flag = dropped.clone();
            let task = operations::spawn_task(async move {
                scopeguard::guard(flag, |flag| {
                    drop(super::TaskState::get());
                    flag.set(true);
                })
            });
            task.wait().await.unwrap();
            operations::virtual_clock_set_idle_advance(move |_, _| {
                let _ = &task;
                None
            });
            retire();
            assert!(dropped.get());
        }
    }

    #[cfg(feature = "virtual-clock")]
    #[crate::test]
    async fn replacing_the_clock_discards_the_old_callback_and_advance() {
        let ready = Rc::new(AsyncEvent::new());
        let wake = ready.clone();
        operations::virtual_clock_enable(true);
        operations::virtual_clock_set_idle_advance(move |_, _| {
            operations::virtual_clock_enable(false);
            operations::virtual_clock_enable(true);
            wake.set();
            Some(std::time::Duration::from_secs(60))
        });
        ready.wait().await.unwrap();
        assert!(!operations::virtual_clock_has_idle_advance());
        assert_eq!(
            operations::virtual_clock_now(),
            operations::virtual_clock_epoch()
        );
        operations::virtual_clock_enable(false);
    }

    #[cfg(feature = "virtual-clock")]
    #[crate::test]
    async fn retired_callback_can_install_a_new_clock_and_callback() {
        for advance in [None, Some(std::time::Duration::from_secs(60))] {
            // Create the timeout before enabling virtual time so a missed wake fails the test.
            let timeout = operations::sleep(std::time::Duration::from_secs(2));
            let ready = Rc::new(AsyncEvent::new());
            let guard = scopeguard::guard(ready.clone(), |wake| {
                operations::virtual_clock_enable(true);
                operations::virtual_clock_set_idle_advance(move |_, _| {
                    wake.set();
                    None
                });
            });
            operations::virtual_clock_enable(true);
            operations::virtual_clock_set_idle_advance(move |_, _| {
                let _ = &guard;
                operations::virtual_clock_enable(false);
                advance
            });

            match futures::future::select(ready.wait(), timeout).await {
                futures::future::Either::Left((result, _)) => result.unwrap(),
                futures::future::Either::Right(_) => panic!("replacement callback did not run"),
            }
            assert_eq!(
                operations::virtual_clock_now(),
                operations::virtual_clock_epoch()
            );
            operations::virtual_clock_enable(false);
        }
    }

    #[cfg(feature = "virtual-clock")]
    #[crate::test]
    async fn idle_callback_can_retire_itself() {
        use std::cell::Cell;

        for retire in [operations::virtual_clock_clear_idle_advance as fn(), || {
            operations::virtual_clock_enable(false)
        }] {
            operations::virtual_clock_enable(true);
            let dropped = Rc::new(Cell::new(false));
            let guard = scopeguard::guard(dropped.clone(), |flag| {
                drop(super::TaskState::get());
                flag.set(true);
            });
            let ready = Rc::new(AsyncEvent::new());
            let wake = ready.clone();
            operations::virtual_clock_set_idle_advance(move |_, _| {
                let _ = &guard;
                retire();
                wake.set();
                None
            });
            ready.wait().await.unwrap();
            assert!(dropped.get());
        }
    }

    #[cfg(feature = "virtual-clock")]
    #[crate::test]
    async fn remote_wake_during_idle_callback_precedes_advance() {
        operations::virtual_clock_enable(true);
        let start = operations::virtual_clock_now();
        let (tx, mut rx) = operations::remote_event();
        operations::virtual_clock_set_idle_advance(move |_, _| {
            operations::virtual_clock_clear_idle_advance();
            tx.notify().unwrap();
            Some(std::time::Duration::from_secs(1))
        });
        rx.wait().await.unwrap();
        assert_eq!(operations::virtual_clock_now(), start);
        operations::virtual_clock_enable(false);
    }

    #[crate::test]
    async fn task_spawn_panic_test() {
        let task1 = operations::spawn_task(async {
            panic!("abort!");
        });
        let task2 = operations::spawn_task(async { Err(Errno::INVAL) as Result<i32, Errno> });
        let task3 = operations::spawn_task(async { Ok(1i32) as Result<i32, Errno> });

        let result1 = task1.await;
        let result2 = task2.await;
        let result3 = task3.await;

        match result1 {
            Err(TaskHandleError::Panic(payload)) => {
                assert_eq!(*payload.downcast::<&str>().unwrap(), "abort!")
            }
            _ => panic!("task1 should have panicked"),
        }

        assert_eq!(result2.unwrap().unwrap_err(), Errno::INVAL);
        assert_eq!(result3.unwrap().unwrap(), 1i32);
    }

    #[test]
    fn test_thread_spawn_panic() {
        fn test_spawn(panic: bool) -> std::thread::JoinHandle<Result<(), Errno>> {
            std::thread::spawn(move || {
                if panic {
                    panic!("abort!");
                } else {
                    Err(Errno::INVAL)
                }
            })
        }

        let handle1 = test_spawn(true);
        let handle2 = test_spawn(false);

        let result1 = handle1.join();
        let result2 = handle2.join();

        assert_eq!(*result1.unwrap_err().downcast::<&str>().unwrap(), "abort!");
        assert_eq!(result2.unwrap().unwrap_err(), Errno::INVAL);
    }

    #[crate::test]
    async fn test_shutdown_with_pending_borrowed_io() {
        // Regression test for the panic at `current_task.as_ref().unwrap()`
        // in RingFuture::Drop.
        //
        // The runtime exit path (block_on after the loop) takes ownership of
        // the TaskState, drops it, and only then drops the per-thread tasks.
        // During those drops `current_task` is None. If a Task being dropped
        // owns a still-Submitted RingFuture borrowing user resources (e.g. a
        // stack buffer), RingFuture::Drop reaches its
        // pending_io_with_borrowed_resources branch and previously unwrapped
        // a None current_task, panicking.
        //
        // Reproducing this requires two things at shutdown time:
        //   1. The task actually drops (not held alive by a Waker→Rc<Task>
        //      cycle from a Submitted Completion).
        //   2. The task owns a Submitted RingFuture with borrowed resources.
        //
        // We satisfy (1) by suspending with `yield_io()` (no Rc<Task> in its
        // wake path) and (2) by manually polling a `read` RingFuture with a
        // no-op waker so the Completion never captures the task's real waker.

        use std::future::Future;
        use std::pin::Pin;
        use std::task::{Context, Waker};

        let ready = Rc::new(AsyncEvent::new());
        let _task = {
            let ready = ready.clone();
            operations::spawn_task(async move {
                // Pipe with no writer — the read will never complete.
                let (read_fd, _write_fd) = crate::pipe::pipe().unwrap();
                let mut buf = [0u8; 16];

                // Drive the read RingFuture to Submitted state using a
                // throwaway no-op waker so the Completion does NOT hold an
                // Rc<Task>. This avoids the cycle that would otherwise leak
                // the task across shutdown.
                let mut read_fut = Box::pin(operations::read(&read_fd, &mut buf));
                let noop = Waker::noop();
                let mut cx = Context::from_waker(noop);
                let _ = Pin::as_mut(&mut read_fut).poll(&mut cx);

                ready.set();
                // Suspend cooperatively using yield_io; its wake path is
                // index-based and does not hold an Rc<Task>, so the task is
                // free to be dropped cleanly during runtime shutdown.
                loop {
                    operations::yield_io().await;
                }
            })
        };

        // Wait for the spawned task to submit its read I/O.
        ready.wait().await.unwrap();

        // Trigger runtime exit. The spawned task's pending RingFuture (with
        // borrowed buffer) will be dropped after current_task has been
        // cleared, exercising the Drop path that previously unwrapped.
        operations::shutdown_loop();
    }

    #[crate::test]
    async fn test_dangerous_task_drop() {
        let ready = Rc::new(AsyncEvent::new());
        let _task = {
            let ready = ready.clone();
            operations::spawn_task(async move {
                let _guard = scopeguard::guard((), |_| {
                    // when the task is dropped while the guard is active, this guard will
                    // be invoked which will recursively borrow_mut on task_state.
                    println!("Activity id: {}", operations::get_activity_id());
                });
                ready.set();
                loop {
                    operations::yield_io().await;
                }
            })
        };

        // wait for the task to get past the point where guard is active
        ready.wait().await.unwrap();

        // shut down and let loop clean up tasks
        operations::shutdown_loop();
    }

    #[test]
    fn test_busy_poll_always() {
        crate::run_test_with_handle(
            "test_busy_poll_always",
            async |_| {
                operations::sleep(std::time::Duration::from_millis(100))
                    .await
                    .unwrap();
                let wait_count = crate::task::TaskState::get().enter_stats_wait.count;
                assert_eq!(wait_count, 0);
            },
            false,
            BusyPoll::Always,
        );
    }

    #[test]
    fn test_busy_poll_always_reaps_completion_without_enter_after_submit() {
        crate::run_test_with_handle(
            "test_busy_poll_always_reaps_completion_without_enter_after_submit",
            async |_| {
                operations::yield_io().await;
                let enter_count = crate::task::TaskState::get().enter_stats.count;

                let (read_fd, write_fd) = crate::pipe::pipe().unwrap();
                let writer = std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    assert_eq!(rustix::io::write(&write_fd, b"x").unwrap(), 1);
                });

                let mut buf = [0u8; 1];
                assert_eq!(operations::read(&read_fd, &mut buf).await.unwrap(), 1);
                assert_eq!(buf, [b'x']);
                writer.join().unwrap();

                let enter_count_after_completion = crate::task::TaskState::get().enter_stats.count;
                assert_eq!(enter_count_after_completion, enter_count + 1);
                assert_eq!(crate::task::TaskState::get().enter_stats_wait.count, 0);
            },
            false,
            BusyPoll::Always,
        );
    }

    #[test]
    fn test_busy_poll_never() {
        crate::run_test_with_handle(
            "test_busy_poll_never",
            async |_| {
                operations::sleep(std::time::Duration::from_millis(100))
                    .await
                    .unwrap();
                let wait_count = crate::task::TaskState::get().enter_stats_wait.count;
                assert_ne!(wait_count, 0);
            },
            false,
            BusyPoll::Never,
        );
    }

    /// Regression test for in_flight_io accounting drift.
    ///
    /// Each `read_with_timeout(_, _, Some(_))` submits a linked pair of SQEs
    /// (read + link_timeout -> 2 SQEs, 2 CQEs) and increments `in_flight_io`
    /// by 2. When the CQEs are drained in `process_completions`, the counter
    /// must be decremented by the actual number of CQEs consumed.
    #[crate::test]
    async fn test_in_flight_io_accounting_with_linked_timeouts() {
        use futures::future::join_all;
        use std::time::Duration;

        // Yield once so the runtime-server task starts its recv_message()
        // read, establishing the steady-state baseline for in_flight_io.
        operations::sleep(Duration::from_millis(1)).await.unwrap();
        let baseline = crate::task::TaskState::get().stats.in_flight_io.get();

        for _ in 0..200 {
            let mut writers = Vec::new();
            let futs: Vec<_> = (0..50)
                .map(|_| {
                    let (reader, writer) = crate::pipe::bipipe();
                    writers.push(writer);
                    async move {
                        let mut buf = [0u8; 1];
                        let _ = operations::read_with_timeout(
                            &reader,
                            &mut buf,
                            Some(Duration::from_millis(1)),
                        )
                        .await;
                    }
                })
                .collect();
            join_all(futs).await;
            drop(writers);
        }

        // One more event-loop iteration to drain any trailing CQEs.
        operations::sleep(Duration::from_millis(1)).await.unwrap();

        let after = crate::task::TaskState::get().stats.in_flight_io.get();
        assert_eq!(
            after, baseline,
            "in_flight_io drifted from {baseline} to {after} after linked-timeout operations; \
             CQE completion counting is broken"
        );
    }

    #[test]
    fn test_busy_poll_until() {
        crate::run_test_with_handle(
            "test_busy_poll_until",
            async |_| {
                operations::sleep(std::time::Duration::from_millis(1))
                    .await
                    .unwrap();

                // should not have waited during above sleep
                let wait_count = crate::task::TaskState::get().enter_stats_wait.count;
                assert_eq!(wait_count, 0);

                operations::sleep(std::time::Duration::from_millis(100))
                    .await
                    .unwrap();

                // should have waiting during this sleep
                let wait_count = crate::task::TaskState::get().enter_stats_wait.count;
                assert_ne!(wait_count, 0);
            },
            false,
            BusyPoll::Until(std::time::Duration::from_millis(10)),
        );
    }

    #[test]
    fn test_exit_when_empty_waits_for_spawned_tasks() {
        use std::cell::Cell;
        use std::rc::Rc;

        let spawned_completed = Rc::new(Cell::new(false));
        let flag = spawned_completed.clone();

        let configuration = crate::Configuration::new()
            .set_exit_behavior(crate::configuration::ExitBehavior::WhenEmpty);
        let result = crate::run_with_configuration(
            0,
            async move {
                let event = Rc::new(AsyncEvent::new());
                let spawned_event = event.clone();
                operations::spawn_task(async move {
                    // Wait until main task signals it is about to exit.
                    spawned_event.wait().await.unwrap();
                    flag.set(true);
                });
                // Signal the spawned task, then exit main.
                event.set();
                42
            },
            configuration,
        );

        assert_eq!(result.unwrap().unwrap(), 42);
        // With WhenEmpty, the runtime waits for all tasks including the spawned one.
        assert!(spawned_completed.get());
    }

    #[test]
    fn test_exit_when_main_task_completes() {
        let configuration = crate::Configuration::new()
            .set_exit_behavior(crate::configuration::ExitBehavior::WhenMainTaskCompletes);
        let result = crate::run_with_configuration(
            0,
            async move {
                operations::spawn_task(async move {
                    // Loop forever — runtime should exit without waiting for this.
                    loop {
                        operations::yield_io().await;
                    }
                });
                42
            },
            configuration,
        );

        // The runtime returned the main task's result despite the spawned task still running.
        assert_eq!(result.unwrap().unwrap(), 42);
    }
}
