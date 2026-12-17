//! Renesas FSP implementations of the Pictorus platform traits.

#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]

// Only for `From<FspError> for PictorusError`, which formats into two `String`s.
// Nothing in the protocol implementations allocates.
#[cfg(feature = "alloc")]
extern crate alloc;

mod error;

pub mod adc_protocol;
pub mod app;
pub mod dac_protocol;
pub mod gpio_protocol;
pub mod peripherals;
pub mod pwm_protocol;

pub use adc_protocol::{FspAdcChannel, FspAdcUnit};
pub use dac_protocol::FspDac;
pub use error::{FspError, Result};
pub use gpio_protocol::{FspInputPin, FspOutputPin, FspPin, Ioport};
pub use peripherals::Peripherals;
pub use pwm_protocol::FspPwm;
