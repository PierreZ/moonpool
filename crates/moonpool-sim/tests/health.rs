//! `moonpool_health::Health` under the deterministic executor.

use moonpool_health::{Health, State};
use moonpool_sim::executor::{Executor, spawn, until_stalled};

/// A reader task sleeps until the tree changes. A task that is aborted drops its
/// handle, so its part closes, and that wakes the reader too.
#[test]
fn a_reader_follows_tasks_that_report_and_that_die() {
    for seed in 0..20 {
        let mut executor = Executor::new(seed);
        executor.block_on(async {
            let machine = Health::new("machine");
            machine.settled();
            let replica = machine.child("replica");
            let task = spawn("replica", async move {
                replica.working("replica behind", "1 of 2");
                std::future::pending::<()>().await;
            });

            let reader = machine.clone();
            let wait = spawn("reader", async move {
                let mut report = reader.report();
                while report.state != State::Settled {
                    reader.changed(report.version).await;
                    report = reader.report();
                }
                report
            });

            until_stalled().await;
            assert_eq!(machine.report().open[0].what, "replica behind");
            assert!(!wait.is_finished());

            task.abort();
            let report = wait.await.expect("the reader completes");
            assert_eq!(report, machine.report());
        });
    }
}
