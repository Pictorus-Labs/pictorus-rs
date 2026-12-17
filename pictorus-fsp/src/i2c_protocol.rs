//! I2C master transactions, driven through the I2C master vtable.
//!
//! An I2C bus is opened once and may carry several Pictorus I2C peripherals,
//! each a device at its own address. So this is split in two, as ADC is: a bus
//! owns opening the instance and running transfers on it, and [`FspI2c`] is the
//! model's peripheral, which holds its own buffers and names its slave address
//! before every transaction. The address comes from the model's blocks; the one
//! in the instance's cfg is never used. Bitrate, pins and everything else are
//! the configurator's.
//!
//! # Transactions
//!
//! An input block writes its command byte, issues a repeated start, and reads
//! `read_bytes` bytes. An output block writes its command byte followed by its
//! data as one transfer with one stop: a stop between a register address and
//! its data would leave most devices with a dangling address write. Reads are
//! not cached between ticks.
//!
//! # Waiting, and failure
//!
//! FSP transfers complete in an ISR, so each one waits on its bus's
//! `EventFlag` for up to [`TRANSFER_TIMEOUT`], plus time for its length at
//! 100 kHz. A transfer that fails to
//! start, is reported aborted, or times out is followed by `abort` before
//! anything returns. That guarantees the driver's ISR no longer touches the
//! wrapper's buffer, and clears the driver's record of a pending repeated
//! start: `r_iic_master` would otherwise keep it after a failed write-then-read
//! and refuse every later `slaveAddressSet` with `FSP_ERR_IN_USE`.
//!
//! A failed read yields an empty slice, so the block's staleness tracking
//! counts it as a missed update.

use core::time::Duration;

use pictorus_blocks::{I2cInputBlockParams, I2cOutputBlockParams};
use pictorus_traits::{ByteSliceSignal, InputBlock, ModelClock, OutputBlock, PassBy};
use renesas_fsp_sys::{
    i2c_master_addr_mode_t, i2c_master_api_t, i2c_master_callback_args_t, i2c_master_event_t,
    i2c_master_instance_t,
};

use crate::buffer::TransferBuffer;
use crate::error::{FspError, Result, check};
use crate::sync::EventFlag;

/// Distinct I2C buses one model can use.
///
/// Not a limit on I2C peripherals: any number of them can share a bus.
pub const MAX_I2C_BUSES: usize = 4;

/// The fixed part of the bound on one transfer, which is what a wedged slave
/// holding the bus costs per transfer. No platform defines a canonical value.
pub const TRANSFER_TIMEOUT: Duration = Duration::from_millis(50);

/// The part of the bound that grows with the transfer: one byte plus its
/// acknowledge at 100 kHz, the slowest rate `i2c_master_rate_t` names. A full
/// buffer at that rate takes about 92 ms, which the fixed part alone would cut
/// short.
const BYTE_TIMEOUT: Duration = Duration::from_micros(90);

/// The bound on a transfer of `bytes` data bytes, plus its address byte.
fn transfer_timeout(bytes: usize) -> Duration {
    TRANSFER_TIMEOUT + BYTE_TIMEOUT * (bytes as u32 + 1)
}

const EVENT_COMPLETE: u32 = 1 << 0;
const EVENT_ABORTED: u32 = 1 << 1;

/// One flag per bus. A driver's callback context must stay put for as long as
/// the callback is registered, and wrappers move, so the flags live here.
static BUS_EVENTS: [EventFlag; MAX_I2C_BUSES] = [const { EventFlag::new() }; MAX_I2C_BUSES];

/// Called by FSP in ISR context.
unsafe extern "C" fn i2c_callback(args: *mut i2c_master_callback_args_t) {
    // SAFETY: FSP passes a valid pointer for the duration of the callback.
    let Some(args) = (unsafe { args.as_ref() }) else {
        return;
    };
    // SAFETY: p_context is the &'static EventFlag registered in `open`.
    let Some(flag) = (unsafe { args.p_context.cast::<EventFlag>().as_ref() }) else {
        return;
    };

    flag.set(match args.event {
        i2c_master_event_t::I2C_MASTER_EVENT_RX_COMPLETE
        | i2c_master_event_t::I2C_MASTER_EVENT_TX_COMPLETE => EVENT_COMPLETE,
        i2c_master_event_t::I2C_MASTER_EVENT_ABORTED => EVENT_ABORTED,
        // START and BYTE_ACK report progress, not an outcome. Publishing them
        // would end a wait before the transfer had.
        _ => return,
    });
}

/// One I2C master instance, opened with this crate's callback registered.
#[derive(Debug, Copy, Clone)]
struct I2cBus {
    instance: *const i2c_master_instance_t,
    flag: &'static EventFlag,
}

impl I2cBus {
    /// # Safety
    ///
    /// `instance` must point at a live `i2c_master_instance_t` from the
    /// generated `ra_gen/hal_data.c`, and must outlive every [`FspI2c`] on this
    /// bus. `flag` must not be registered with any other bus.
    unsafe fn open(
        instance: *const i2c_master_instance_t,
        flag: &'static EventFlag,
    ) -> Result<Self> {
        let bus = Self { instance, flag };

        {
            let (instance_ref, api) = bus.parts()?;
            // Required up front: without `abort`, a timed-out transfer could
            // not be stopped, and its ISR would go on writing into a buffer
            // that has been handed back to the model.
            api.abort.ok_or(FspError::UNIMPLEMENTED)?;
            let open = api.open.ok_or(FspError::UNIMPLEMENTED)?;
            // SAFETY: caller's contract; p_cfg is the generated const cfg.
            check(unsafe { open(instance_ref.p_ctrl, instance_ref.p_cfg) })?;
        }

        if let Err(err) = bus.register_callback() {
            bus.close();
            return Err(err);
        }

        Ok(bus)
    }

    fn parts(&self) -> Result<(&i2c_master_instance_t, &i2c_master_api_t)> {
        // SAFETY: open's contract.
        let instance = unsafe { self.instance.as_ref() }.ok_or(FspError::NULL_INSTANCE)?;
        let api = unsafe { instance.p_api.as_ref() }.ok_or(FspError::NULL_INSTANCE)?;
        Ok((instance, api))
    }

    fn register_callback(&self) -> Result<()> {
        let (instance, api) = self.parts()?;
        let callback_set = api.callbackSet.ok_or(FspError::UNIMPLEMENTED)?;
        // Null callback memory: FSP's I2C drivers need it only in a TrustZone
        // secure build calling back into non-secure code.
        //
        // SAFETY: open's contract. `flag` is 'static, so the context pointer
        // outlives every interrupt.
        check(unsafe {
            callback_set(
                instance.p_ctrl,
                Some(i2c_callback),
                core::ptr::from_ref(self.flag).cast_mut().cast(),
                core::ptr::null_mut(),
            )
        })
    }

    /// Address the next transfers to the 7-bit `address`.
    fn select(&self, address: u8) -> Result<()> {
        let (instance, api) = self.parts()?;
        let set = api.slaveAddressSet.ok_or(FspError::UNIMPLEMENTED)?;
        // SAFETY: open's contract.
        check(unsafe {
            set(
                instance.p_ctrl,
                u32::from(address),
                i2c_master_addr_mode_t::I2C_MASTER_ADDR_MODE_7BIT,
            )
        })
    }

    /// Transmit `buffer`. `restart` holds the bus for a following transfer
    /// instead of ending with a stop.
    fn write(&self, buffer: &mut TransferBuffer, restart: bool) -> Result<()> {
        self.transfer(false, buffer, restart)
    }

    /// Receive into `buffer`, which must already be sized and non-empty.
    fn read(&self, buffer: &mut TransferBuffer, restart: bool) -> Result<()> {
        self.transfer(true, buffer, restart)
    }

    fn transfer(&self, read: bool, buffer: &mut TransferBuffer, restart: bool) -> Result<()> {
        let result = self.start_and_wait(read, buffer, restart);
        if result.is_err() {
            self.abort();
        }
        result
    }

    fn start_and_wait(&self, read: bool, buffer: &mut TransferBuffer, restart: bool) -> Result<()> {
        let (instance, api) = self.parts()?;
        let start = if read { api.read } else { api.write }.ok_or(FspError::UNIMPLEMENTED)?;

        self.flag.clear();
        // SAFETY: open's contract. The driver keeps the buffer pointer until
        // the transfer ends, and `transfer` does not return until the callback
        // has reported the end or `abort` has stopped the driver, all while
        // `buffer` is mutably borrowed. `write` takes `*mut u8` even though it
        // only reads; that is FSP's declaration.
        check(unsafe {
            start(
                instance.p_ctrl,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                restart,
            )
        })?;

        match self.flag.wait(
            EVENT_COMPLETE | EVENT_ABORTED,
            transfer_timeout(buffer.len()),
        ) {
            None => Err(FspError::TRANSFER_TIMEOUT),
            Some(bits) if bits & EVENT_ABORTED != 0 => Err(FspError::TRANSFER_ABORTED),
            Some(_) => Ok(()),
        }
    }

    /// Stop whatever the driver is doing and return it to idle.
    fn abort(&self) {
        if let Ok((instance, api)) = self.parts()
            && let Some(abort) = api.abort
        {
            // SAFETY: open's contract.
            let _ = unsafe { abort(instance.p_ctrl) };
        }
    }

    /// Undo `open` so a failed construction does not strand the peripheral.
    fn close(&self) {
        if let Ok((instance, api)) = self.parts()
            && let Some(close) = api.close
        {
            // SAFETY: open's contract; the instance was opened before this.
            let _ = unsafe { close(instance.p_ctrl) };
        }
    }
}

/// The I2C buses a model has opened, keyed by instance pointer.
///
/// `open` on an already-open instance returns `FSP_ERR_ALREADY_OPEN`, so a
/// model with two devices on one bus would fail on its second without this.
#[derive(Debug)]
pub(crate) struct I2cBuses {
    opened: [Option<I2cBus>; MAX_I2C_BUSES],
    events: &'static [EventFlag; MAX_I2C_BUSES],
}

impl Default for I2cBuses {
    fn default() -> Self {
        Self::with_events(&BUS_EVENTS)
    }
}

impl I2cBuses {
    fn with_events(events: &'static [EventFlag; MAX_I2C_BUSES]) -> Self {
        Self {
            opened: [None; MAX_I2C_BUSES],
            events,
        }
    }

    /// A peripheral on the bus behind `instance`, opening the bus on first use.
    ///
    /// # Safety
    ///
    /// `instance` must point at a live `i2c_master_instance_t` from the
    /// generated `ra_gen/hal_data.c`, and must outlive the returned wrapper.
    pub(crate) unsafe fn open(&mut self, instance: *const i2c_master_instance_t) -> Result<FspI2c> {
        if let Some(bus) = self
            .opened
            .iter()
            .flatten()
            .find(|bus| core::ptr::eq(bus.instance, instance))
        {
            return Ok(FspI2c::new(*bus));
        }

        // Checked before opening, so that running out of slots does not leave
        // a bus open with nothing recording it.
        let (slot, flag) = self
            .opened
            .iter_mut()
            .zip(self.events)
            .find(|(slot, _)| slot.is_none())
            .ok_or(FspError::TOO_MANY_UNITS)?;

        // SAFETY: caller's contract; each flag belongs to exactly one slot.
        let bus = unsafe { I2cBus::open(instance, flag) }?;
        *slot = Some(bus);
        Ok(FspI2c::new(bus))
    }
}

/// One Pictorus I2C peripheral: a device on an I2C bus, read and written by the
/// model's I2C blocks.
#[derive(Debug)]
pub struct FspI2c {
    bus: I2cBus,
    tx: TransferBuffer,
    rx: TransferBuffer,
}

impl FspI2c {
    fn new(bus: I2cBus) -> Self {
        Self {
            bus,
            tx: TransferBuffer::new(),
            rx: TransferBuffer::new(),
        }
    }

    /// Write `command`, then read `len` bytes after a repeated start.
    fn read_register(&mut self, address: u8, command: u8, len: usize) -> Result<()> {
        self.rx.resize_zeroed(len)?;
        self.tx.fill_from(&[&[command]])?;
        self.bus.select(address)?;
        // FSP's I2C drivers reject a zero-length read, and a write that holds
        // the bus for one would leave it held.
        if len == 0 {
            return self.bus.write(&mut self.tx, false);
        }
        self.bus.write(&mut self.tx, true)?;
        self.bus.read(&mut self.rx, false)
    }

    /// Write `command` followed by `data`, as one transfer.
    fn write_register(&mut self, address: u8, command: u8, data: &[u8]) -> Result<()> {
        self.tx.fill_from(&[&[command], data])?;
        self.bus.select(address)?;
        self.bus.write(&mut self.tx, false)
    }
}

impl InputBlock for FspI2c {
    type Output = ByteSliceSignal;
    type Parameters = I2cInputBlockParams;

    fn input(
        &mut self,
        parameters: &Self::Parameters,
        _context: &dyn ModelClock,
    ) -> PassBy<'_, Self::Output> {
        if self
            .read_register(
                parameters.address,
                parameters.command,
                parameters.read_bytes,
            )
            .is_err()
        {
            // TODO: Error handling in FSP
            self.rx.clear();
        }
        self.rx.as_slice()
    }
}

impl OutputBlock for FspI2c {
    type Inputs = ByteSliceSignal;
    type Parameters = I2cOutputBlockParams;

    fn output(
        &mut self,
        parameters: &Self::Parameters,
        _context: &dyn ModelClock,
        inputs: PassBy<'_, Self::Inputs>,
    ) {
        if self
            .write_register(parameters.address, parameters.command, inputs)
            .is_err()
        {
            // TODO: Error handling in FSP
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::cell::{Cell, RefCell};
    use core::ffi::c_void;
    use core::ptr::NonNull;
    use std::boxed::Box;
    use std::collections::VecDeque;
    use std::vec;
    use std::vec::Vec;

    use renesas_fsp_sys::{fsp_err_t, i2c_master_cfg_t, i2c_master_ctrl_t};

    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Call {
        Open,
        CallbackSet,
        Address(u32),
        Write(Vec<u8>, bool),
        Read(usize, bool),
        Abort,
        Close,
    }

    /// What the driver does with one transfer.
    #[derive(Debug, Copy, Clone)]
    enum Outcome {
        /// Starts, and the callback reports completion.
        Complete,
        /// Starts, and the callback reports an abort, as on a NACK.
        Aborted,
        /// Starts, and no callback ever arrives.
        Silent,
        /// Refuses to start.
        Rejected,
    }

    type Callback = unsafe extern "C" fn(*mut i2c_master_callback_args_t);

    /// An I2C master driver behind a real `i2c_master_api_t`. Its transfers
    /// call back synchronously, standing in for the ISR.
    #[derive(Default)]
    struct FakeI2c {
        calls: RefCell<Vec<Call>>,
        /// Outcomes for the next transfers, in order. Complete once empty.
        outcomes: RefCell<VecDeque<Outcome>>,
        /// A non-transfer call that returns an error, if any.
        failing: Cell<Option<&'static str>>,
        /// The bytes a read delivers.
        device_data: RefCell<Vec<u8>>,
        callback: Cell<Option<Callback>>,
        context: Cell<Option<NonNull<c_void>>>,
    }

    impl FakeI2c {
        fn record(&self, call: Call, name: &'static str) -> fsp_err_t {
            self.calls.borrow_mut().push(call);
            if self.failing.get() == Some(name) {
                fsp_err_t::FSP_ERR_ASSERTION
            } else {
                fsp_err_t::FSP_SUCCESS
            }
        }

        fn calls(&self) -> Vec<Call> {
            core::mem::take(&mut *self.calls.borrow_mut())
        }

        fn then(&self, outcomes: &[Outcome]) {
            self.outcomes.borrow_mut().extend(outcomes);
        }

        /// Run a transfer that has been recorded: start it, and call back.
        fn transfer(&self) -> fsp_err_t {
            let outcome = self
                .outcomes
                .borrow_mut()
                .pop_front()
                .unwrap_or(Outcome::Complete);
            let event = match outcome {
                Outcome::Complete => i2c_master_event_t::I2C_MASTER_EVENT_TX_COMPLETE,
                Outcome::Aborted => i2c_master_event_t::I2C_MASTER_EVENT_ABORTED,
                Outcome::Silent => return fsp_err_t::FSP_SUCCESS,
                Outcome::Rejected => return fsp_err_t::FSP_ERR_IN_USE,
            };
            self.notify(i2c_master_event_t::I2C_MASTER_EVENT_START);
            self.notify(event);
            fsp_err_t::FSP_SUCCESS
        }

        fn notify(&self, event: i2c_master_event_t) {
            let mut args = i2c_master_callback_args_t {
                p_context: self
                    .context
                    .get()
                    .map_or(core::ptr::null_mut(), NonNull::as_ptr),
                event,
            };
            let callback = self.callback.get().expect("transfer before callbackSet");
            unsafe { callback(&mut args) };
        }
    }

    fn fake(ctrl: *mut i2c_master_ctrl_t) -> &'static FakeI2c {
        unsafe { &*(ctrl as *const FakeI2c) }
    }

    unsafe extern "C" fn open(
        ctrl: *mut i2c_master_ctrl_t,
        _cfg: *const i2c_master_cfg_t,
    ) -> fsp_err_t {
        fake(ctrl).record(Call::Open, "open")
    }

    unsafe extern "C" fn callback_set(
        ctrl: *mut i2c_master_ctrl_t,
        callback: Option<Callback>,
        context: *mut c_void,
        _memory: *mut i2c_master_callback_args_t,
    ) -> fsp_err_t {
        let fake = fake(ctrl);
        fake.callback.set(callback);
        fake.context.set(NonNull::new(context));
        fake.record(Call::CallbackSet, "callbackSet")
    }

    unsafe extern "C" fn slave_address_set(
        ctrl: *mut i2c_master_ctrl_t,
        slave: u32,
        _mode: i2c_master_addr_mode_t,
    ) -> fsp_err_t {
        fake(ctrl).record(Call::Address(slave), "slaveAddressSet")
    }

    unsafe extern "C" fn write(
        ctrl: *mut i2c_master_ctrl_t,
        src: *mut u8,
        bytes: u32,
        restart: bool,
    ) -> fsp_err_t {
        let data = unsafe { core::slice::from_raw_parts(src, bytes as usize) }.to_vec();
        fake(ctrl).record(Call::Write(data, restart), "write");
        fake(ctrl).transfer()
    }

    unsafe extern "C" fn read(
        ctrl: *mut i2c_master_ctrl_t,
        dest: *mut u8,
        bytes: u32,
        restart: bool,
    ) -> fsp_err_t {
        let fake = fake(ctrl);
        fake.record(Call::Read(bytes as usize, restart), "read");
        let data = fake.device_data.borrow();
        let len = data.len().min(bytes as usize);
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), dest, len) };
        fake.transfer()
    }

    unsafe extern "C" fn abort(ctrl: *mut i2c_master_ctrl_t) -> fsp_err_t {
        fake(ctrl).record(Call::Abort, "abort")
    }

    unsafe extern "C" fn close(ctrl: *mut i2c_master_ctrl_t) -> fsp_err_t {
        fake(ctrl).record(Call::Close, "close")
    }

    const FAKE_API: i2c_master_api_t = i2c_master_api_t {
        open: Some(open),
        read: Some(read),
        write: Some(write),
        abort: Some(abort),
        slaveAddressSet: Some(slave_address_set),
        callbackSet: Some(callback_set),
        statusGet: None,
        close: Some(close),
    };

    static API: i2c_master_api_t = FAKE_API;

    /// The pieces of a generated `hal_data.c` I2C instance. Boxed so their
    /// addresses survive the fixture being moved.
    struct Fixture {
        fake: Box<FakeI2c>,
        _cfg: Box<i2c_master_cfg_t>,
        instance: Box<i2c_master_instance_t>,
    }

    fn fixture_with(api: &'static i2c_master_api_t) -> Fixture {
        let fake = Box::new(FakeI2c::default());
        let cfg: Box<i2c_master_cfg_t> = Box::new(unsafe { core::mem::zeroed() });
        let instance = Box::new(i2c_master_instance_t {
            p_ctrl: &*fake as *const FakeI2c as *mut i2c_master_ctrl_t,
            p_cfg: &*cfg,
            p_api: api,
        });
        Fixture {
            fake,
            _cfg: cfg,
            instance,
        }
    }

    fn fixture() -> Fixture {
        fixture_with(&API)
    }

    impl Fixture {
        fn ptr(&self) -> *const i2c_master_instance_t {
            &*self.instance
        }
    }

    /// Buses with flags of their own, so that tests running in parallel do not
    /// share the crate's static ones.
    fn buses() -> I2cBuses {
        I2cBuses::with_events(Box::leak(Box::new(
            [const { EventFlag::new() }; MAX_I2C_BUSES],
        )))
    }

    fn opened(fixture: &Fixture) -> FspI2c {
        let i2c = unsafe { buses().open(fixture.ptr()) }.unwrap();
        fixture.fake.calls();
        i2c
    }

    struct Clock;

    impl ModelClock for Clock {
        fn timestep(&self) -> Option<Duration> {
            None
        }

        fn time(&self) -> Duration {
            Duration::ZERO
        }

        fn fundamental_timestep(&self) -> Duration {
            Duration::from_millis(1)
        }
    }

    fn input(i2c: &mut FspI2c, address: u8, command: u8, read_bytes: usize) -> Vec<u8> {
        let params =
            I2cInputBlockParams::new(address as f64, command as f64, read_bytes as f64, 0.0);
        i2c.input(&params, &Clock).to_vec()
    }

    fn output(i2c: &mut FspI2c, address: u8, command: u8, data: &[u8]) {
        let params = I2cOutputBlockParams::new(address as f64, command as f64);
        i2c.output(&params, &Clock, data);
    }

    #[test]
    fn open_registers_the_callback() {
        let a = fixture();
        unsafe { buses().open(a.ptr()) }.unwrap();
        assert_eq!(a.fake.calls(), [Call::Open, Call::CallbackSet]);
    }

    #[test]
    fn input_writes_the_command_then_reads_after_a_repeated_start() {
        let a = fixture();
        let mut i2c = opened(&a);
        a.fake.device_data.replace(vec![0xAB, 0xCD]);

        assert_eq!(input(&mut i2c, 0x68, 0x75, 2), [0xAB, 0xCD]);
        assert_eq!(
            a.fake.calls(),
            [
                Call::Address(0x68),
                Call::Write(vec![0x75], true),
                Call::Read(2, false),
            ]
        );
    }

    #[test]
    fn reads_are_not_cached() {
        let a = fixture();
        let mut i2c = opened(&a);
        input(&mut i2c, 1, 2, 1);
        input(&mut i2c, 1, 2, 1);
        let reads = a
            .fake
            .calls()
            .into_iter()
            .filter(|call| matches!(call, Call::Read(..)))
            .count();
        assert_eq!(reads, 2);
    }

    /// FSP rejects a zero-length read, and holding the bus for one would leave
    /// it held, so the command goes out alone with a stop.
    #[test]
    fn a_zero_length_input_writes_the_command_alone() {
        let a = fixture();
        let mut i2c = opened(&a);
        assert!(input(&mut i2c, 0x50, 0x01, 0).is_empty());
        assert_eq!(
            a.fake.calls(),
            [Call::Address(0x50), Call::Write(vec![0x01], false)]
        );
    }

    #[test]
    fn output_prefixes_the_command_in_one_transfer() {
        let a = fixture();
        let mut i2c = opened(&a);
        output(&mut i2c, 0x50, 0x6B, &[1, 2]);
        assert_eq!(
            a.fake.calls(),
            [Call::Address(0x50), Call::Write(vec![0x6B, 1, 2], false)]
        );
    }

    #[test]
    fn a_nacked_read_yields_no_data_and_aborts() {
        let a = fixture();
        let mut i2c = opened(&a);
        a.fake.device_data.replace(vec![1, 2]);
        assert_eq!(input(&mut i2c, 1, 2, 2), [1, 2]);
        a.fake.calls();

        a.fake.then(&[Outcome::Aborted]);
        assert!(input(&mut i2c, 1, 2, 2).is_empty());
        assert_eq!(
            a.fake.calls(),
            [Call::Address(1), Call::Write(vec![2], true), Call::Abort]
        );
    }

    /// The write holds the bus for the read. If the read never completes, the
    /// driver must be aborted, or it would refuse the next transaction.
    #[test]
    fn a_timed_out_read_aborts_and_the_next_input_succeeds() {
        let a = fixture();
        let mut i2c = opened(&a);
        a.fake.device_data.replace(vec![9]);

        a.fake.then(&[Outcome::Complete, Outcome::Silent]);
        assert!(input(&mut i2c, 1, 2, 1).is_empty());
        assert_eq!(
            a.fake.calls(),
            [
                Call::Address(1),
                Call::Write(vec![2], true),
                Call::Read(1, false),
                Call::Abort,
            ]
        );

        assert_eq!(input(&mut i2c, 1, 2, 1), [9]);
    }

    #[test]
    fn a_transfer_that_will_not_start_aborts() {
        let a = fixture();
        let mut i2c = opened(&a);
        a.fake.then(&[Outcome::Rejected]);
        output(&mut i2c, 1, 2, &[3]);
        assert_eq!(
            a.fake.calls(),
            [
                Call::Address(1),
                Call::Write(vec![2, 3], false),
                Call::Abort
            ]
        );
    }

    #[test]
    fn a_rejected_address_yields_no_data() {
        let a = fixture();
        let mut i2c = opened(&a);
        a.fake.failing.set(Some("slaveAddressSet"));
        assert!(input(&mut i2c, 1, 2, 1).is_empty());
        assert_eq!(a.fake.calls(), [Call::Address(1)]);
    }

    #[test]
    fn oversized_transfers_never_reach_the_bus() {
        let a = fixture();
        let mut i2c = opened(&a);
        assert!(input(&mut i2c, 1, 2, TransferBuffer::CAPACITY + 1).is_empty());
        output(&mut i2c, 1, 2, &[0; TransferBuffer::CAPACITY]);
        assert_eq!(a.fake.calls(), []);
    }

    /// Two devices on one bus open it once and are each addressed in turn.
    #[test]
    fn peripherals_on_one_bus_share_it() {
        let a = fixture();
        let mut buses = buses();
        let mut first = unsafe { buses.open(a.ptr()) }.unwrap();
        let mut second = unsafe { buses.open(a.ptr()) }.unwrap();
        assert_eq!(a.fake.calls(), [Call::Open, Call::CallbackSet]);

        output(&mut first, 0x10, 0, &[]);
        output(&mut second, 0x20, 0, &[]);
        assert_eq!(
            a.fake.calls(),
            [
                Call::Address(0x10),
                Call::Write(vec![0], false),
                Call::Address(0x20),
                Call::Write(vec![0], false),
            ]
        );
    }

    #[test]
    fn distinct_buses_beyond_the_limit_are_refused_before_opening() {
        let fixtures: Vec<Fixture> = (0..=MAX_I2C_BUSES).map(|_| fixture()).collect();
        let mut buses = buses();
        for f in &fixtures[..MAX_I2C_BUSES] {
            unsafe { buses.open(f.ptr()) }.unwrap();
        }
        let last = &fixtures[MAX_I2C_BUSES];
        assert_eq!(
            unsafe { buses.open(last.ptr()) }.unwrap_err(),
            FspError::TOO_MANY_UNITS
        );
        assert_eq!(last.fake.calls(), []);
    }

    #[test]
    fn a_failed_callback_registration_closes_the_bus() {
        let a = fixture();
        a.fake.failing.set(Some("callbackSet"));
        assert!(unsafe { buses().open(a.ptr()) }.is_err());
        assert_eq!(a.fake.calls(), [Call::Open, Call::CallbackSet, Call::Close]);
    }

    #[test]
    fn a_rejected_open_is_not_closed_and_not_recorded() {
        let a = fixture();
        a.fake.failing.set(Some("open"));
        let mut buses = buses();
        assert!(unsafe { buses.open(a.ptr()) }.is_err());
        assert_eq!(a.fake.calls(), [Call::Open]);

        a.fake.failing.set(None);
        unsafe { buses.open(a.ptr()) }.unwrap();
        assert_eq!(a.fake.calls(), [Call::Open, Call::CallbackSet]);
    }

    #[test]
    fn a_driver_without_abort_is_refused() {
        static NO_ABORT: i2c_master_api_t = i2c_master_api_t {
            abort: None,
            ..FAKE_API
        };
        let a = fixture_with(&NO_ABORT);
        assert_eq!(
            unsafe { buses().open(a.ptr()) }.unwrap_err(),
            FspError::UNIMPLEMENTED
        );
        assert_eq!(a.fake.calls(), []);
    }
}
