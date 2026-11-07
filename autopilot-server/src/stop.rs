use anyhow::Context;
use autopilot_executor::CancelSignal;
use tokio::signal::unix::{self, Signal, SignalKind};

use crate::keyboard::Keyboard;
use crate::pool::{Stop, StopSource};

pub struct StopRequests {
    interrupts: Signal,
    terminations: Signal,
    keyboard: Keyboard,
}

impl StopRequests {
    pub fn listen() -> anyhow::Result<Self> {
        let interrupts =
            unix::signal(SignalKind::interrupt()).context("failed to listen for signals")?;
        let terminations =
            unix::signal(SignalKind::terminate()).context("failed to listen for signals")?;
        let keyboard = Keyboard::listen().context("failed to listen for keys")?;
        Ok(StopRequests {
            interrupts,
            terminations,
            keyboard,
        })
    }
}

impl StopSource for StopRequests {
    async fn recv(&mut self) -> Stop {
        tokio::select! {
            biased;
            Some(()) = self.interrupts.recv() => Stop::Cancel(CancelSignal::Interrupt),
            Some(()) = self.terminations.recv() => Stop::Cancel(CancelSignal::Terminate),
            () = self.keyboard.exit_request() => Stop::Graceful,
        }
    }
}
