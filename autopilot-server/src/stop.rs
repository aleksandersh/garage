use anyhow::Context;
use autopilot_executor::CancelSignal;
use tokio::signal::unix::{self, Signal, SignalKind};

use crate::keyboard::{KeyEvent, Keyboard};
use crate::pool::{Event, EventSource, Stop};

pub struct StopRequests {
    interrupts: Signal,
    terminations: Signal,
    usr1: Signal,
    keyboard: Keyboard,
}

impl StopRequests {
    pub fn listen() -> anyhow::Result<Self> {
        let interrupts =
            unix::signal(SignalKind::interrupt()).context("failed to listen for signals")?;
        let terminations =
            unix::signal(SignalKind::terminate()).context("failed to listen for signals")?;
        let usr1 =
            unix::signal(SignalKind::user_defined1()).context("failed to listen for signals")?;
        let keyboard = Keyboard::listen().context("failed to listen for keys")?;
        Ok(StopRequests {
            interrupts,
            terminations,
            usr1,
            keyboard,
        })
    }
}

impl EventSource for StopRequests {
    async fn recv(&mut self) -> Event {
        tokio::select! {
            biased;
            Some(()) = self.interrupts.recv() => Event::Stop(Stop::Cancel(CancelSignal::Interrupt)),
            Some(()) = self.terminations.recv() => Event::Stop(Stop::Cancel(CancelSignal::Terminate)),
            Some(()) = self.usr1.recv() => Event::Reload,
            event = self.keyboard.next_event() => match event {
                KeyEvent::Exit => Event::Stop(Stop::Graceful),
                KeyEvent::Reload => Event::Reload,
            },
        }
    }
}
