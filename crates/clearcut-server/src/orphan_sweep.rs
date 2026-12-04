// Written by Kone Tshivhinda & Claude
//! Background sweep for orphaned storage objects whose deletion previously failed.

use clearcut_intake::Intake;
use clearcut_objects::ObjectStore;
use std::time::Duration;
use tokio::sync::watch::Receiver;
use tokio::task::JoinHandle;

const BATCH: u16 = 100;
const FIRST_PASS: Duration = Duration::from_secs(30);
const BETWEEN_PASSES: Duration = Duration::from_secs(5 * 60);

pub(crate) fn start<O: ObjectStore + 'static>(
    intake: Intake<O>,
    mut stopped: Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if wait(FIRST_PASS, &mut stopped).await {
            return;
        }
        loop {
            sweep(&intake).await;
            if wait(BETWEEN_PASSES, &mut stopped).await {
                return;
            }
        }
    })
}

async fn wait(duration: Duration, stopped: &mut Receiver<bool>) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(duration) => false,
        _ = stopped.wait_for(|stopped| *stopped) => true,
    }
}

async fn sweep<O: ObjectStore>(intake: &Intake<O>) {
    match intake.sweep_orphan_files(BATCH).await {
        Ok(report) if report.deleted > 0 || report.failed > 0 => {
            tracing::info!(
                deleted = report.deleted,
                failed = report.failed,
                "orphan-file sweep finished"
            );
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(%error, "orphan-file sweep failed");
        }
    }
}
