//! Bridging FSP's interrupt-driven transfers to a synchronous tick.
//!
//! FSP transfer APIs return as soon as a transfer has *started*; completion
//! arrives later, in an ISR callback. There is nothing to poll instead:
//! `i2c_master_status_t` is `{ bool open; }` and nothing more. A model expects
//! every block to have finished when it returns, so a wrapper starts a transfer
//! and then waits on an [`EventFlag`] that its callback sets.
//!
//! The wait has a real time bound. A peripheral that stops answering -- an I2C
//! bus held low by a wedged slave -- costs one transfer's timeout, not the
//! control loop.

use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;

/// A set of events, published by an ISR and consumed by the main loop.
///
/// The read-modify-write is a native LDREX/STREX atomic on Cortex-M33, so no
/// critical section is needed. FSP's own `FSP_CRITICAL_SECTION_ENTER`/`_EXIT`
/// are preprocessor macros and emit no symbol, so Rust could not call them
/// anyway.
#[derive(Debug)]
pub(crate) struct EventFlag {
    bits: AtomicU32,
}

impl EventFlag {
    pub(crate) const fn new() -> Self {
        Self {
            bits: AtomicU32::new(0),
        }
    }

    /// Publish events. Safe to call from an ISR.
    pub(crate) fn set(&self, bits: u32) {
        self.bits.fetch_or(bits, Ordering::Release);
    }

    /// Discard anything published before now.
    ///
    /// Called immediately before starting a transfer, so that a completion left
    /// over from an earlier transfer cannot satisfy this one's wait.
    pub(crate) fn clear(&self) {
        self.bits.store(0, Ordering::Release);
    }

    /// Wait until any bit in `mask` is published, or `timeout` elapses.
    ///
    /// Returns everything published, not just the bits in `mask`, and clears
    /// it. Spins rather than sleeps: FSP owns `main` and the model runs from a
    /// bare loop, so there is no scheduler to yield to.
    pub(crate) fn wait(&self, mask: u32, timeout: Duration) -> Option<u32> {
        let budget_us = timeout.as_micros().min(u32::MAX as u128) as u32;
        let mut waited_us = 0u32;

        loop {
            let bits = self.bits.load(Ordering::Acquire);
            if bits & mask != 0 {
                return Some(self.bits.swap(0, Ordering::Acquire));
            }
            if waited_us >= budget_us {
                return None;
            }
            delay_us(POLL_INTERVAL_US);
            waited_us = waited_us.saturating_add(POLL_INTERVAL_US);
        }
    }
}

/// Granularity of [`EventFlag::wait`].
///
/// `R_BSP_SoftwareDelay` is a calibrated busy loop that waits at least as long
/// as asked, and each poll adds its own overhead, so a wait overshoots its
/// timeout rather than undershooting it.
const POLL_INTERVAL_US: u32 = 1;

#[cfg(not(test))]
fn delay_us(us: u32) {
    // SAFETY: R_BSP_SoftwareDelay is a leaf busy loop in bsp_delay.c with no
    // preconditions, and one of the few BSP entry points that is a real symbol
    // rather than __STATIC_INLINE.
    unsafe {
        renesas_fsp_sys::R_BSP_SoftwareDelay(
            us,
            renesas_fsp_sys::bsp_delay_units_t::BSP_DELAY_UNITS_MICROSECONDS,
        )
    };
}

/// Host tests have no BSP to link against. Without the delay a wait still ends,
/// after `timeout` microseconds' worth of polls.
#[cfg(test)]
fn delay_us(_us: u32) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_returns_everything_published() {
        let flag = EventFlag::new();
        flag.set(0b001);
        flag.set(0b100);
        assert_eq!(flag.wait(0b001, Duration::from_millis(1)), Some(0b101));
        // Taken by the wait.
        assert_eq!(flag.wait(0b111, Duration::ZERO), None);
    }

    #[test]
    fn wait_ignores_bits_outside_the_mask() {
        let flag = EventFlag::new();
        flag.set(0b010);
        assert_eq!(flag.wait(0b001, Duration::from_micros(10)), None);
    }

    #[test]
    fn clear_discards_earlier_events() {
        let flag = EventFlag::new();
        flag.set(0b001);
        flag.clear();
        assert_eq!(flag.wait(0b001, Duration::from_micros(10)), None);
    }
}
