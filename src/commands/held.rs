//! The light a one-shot command is connected to.
//!
//! A connected light does not advertise, so nothing else can find it, the phone
//! app included, and BlueZ keeps the link after the program is gone. So however
//! a command ends, by an error or by Ctrl-C, it has to let go of the light.

use std::sync::{Mutex, MutexGuard};

use anyhow::Result;
use btleplug::platform::Peripheral;
use tracing::warn;

use crate::ble;

static HELD: Mutex<Option<Peripheral>> = Mutex::new(None);

fn held() -> MutexGuard<'static, Option<Peripheral>> {
    HELD.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Note that the command is about to connect to `p`.
pub(super) fn hold(p: &Peripheral) {
    *held() = Some(p.clone());
}

/// Connect to `p` for this command. If that fails the light is let go of at
/// once: its link may have come up all the same.
pub(super) async fn connect(p: &Peripheral) -> Result<ble::NeewerChars> {
    hold(p);
    match ble::connect_and_verify(p).await {
        Ok(chars) => Ok(chars),
        Err(e) => {
            let_go().await;
            Err(e.into())
        }
    }
}

/// Let go of the light the command holds, if it holds one.
pub async fn let_go() {
    let Some(p) = held().take() else { return };
    if let Err(e) = ble::disconnect(&p).await {
        warn!(error = %format!("{e:#}"), "could not disconnect from the light");
    }
}
