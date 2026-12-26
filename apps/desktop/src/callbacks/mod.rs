mod downloads;
mod grabber;
mod media;
mod packages;
mod scheduler;
mod settings;

use crate::state::{SharedViewState, UiCmd};
use crate::ui::MainWindow;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

pub(crate) fn wire_all(
    window: &MainWindow,
    view_state: &Arc<Mutex<SharedViewState>>,
    cmd_tx: &mpsc::Sender<UiCmd>,
) {
    downloads::wire(window, view_state, cmd_tx);
    media::wire(window, view_state, cmd_tx);
    grabber::wire(window, view_state, cmd_tx);
    packages::wire(window, view_state, cmd_tx);
    scheduler::wire(window, view_state, cmd_tx);
    settings::wire(window, view_state, cmd_tx);
}

pub(crate) fn enqueue(tx: &mpsc::Sender<UiCmd>, cmd: UiCmd, win: Option<&MainWindow>) -> bool {
    match tx.try_send(cmd) {
        Ok(()) => true,
        Err(_) => {
            if let Some(win) = win {
                win.set_status_banner("Command queue full — action not sent, please retry.".into());
            }
            false
        }
    }
}
