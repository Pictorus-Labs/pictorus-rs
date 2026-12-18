//! Renesas FSP implementations of the Pictorus platform traits.

#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]

// Only for `From<FspError> for PictorusError`, which formats into two `String`s.
// Nothing in the protocol implementations allocates. The feature also gates I2C,
// because pictorus-blocks only defines the I2C block parameters under `alloc`.
#[cfg(feature = "alloc")]
extern crate alloc;

#[cfg(feature = "alloc")]
mod buffer;
mod error;
#[cfg(feature = "alloc")]
mod sync;

pub mod adc_protocol;
pub mod app;
pub mod dac_protocol;
pub mod gpio_protocol;
#[cfg(feature = "alloc")]
pub mod i2c_protocol;
pub mod peripherals;
pub mod pwm_protocol;

pub use adc_protocol::{FspAdcChannel, FspAdcUnit};
pub use dac_protocol::FspDac;
pub use error::{FspError, Result};
pub use gpio_protocol::{FspInputPin, FspOutputPin, FspPin, Ioport};
#[cfg(feature = "alloc")]
pub use i2c_protocol::FspI2c;
pub use peripherals::Peripherals;
pub use pwm_protocol::FspPwm;
