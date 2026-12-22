# Pictorus FSP

Pictorus platform drivers for Renesas RA parts running under the Flexible
Software Package that is built on [`renesas-fsp-sys`](../renesas-fsp-sys/).

## Shape

```
c/rm_pictorus_app.h      the C/Rust seam, canonical copy
c/rm_pictorus_app.c      the FSP-side shim: heap, time base, tick loop
c/shim/                  a stand-in for the configurator-generated cfg header,
                         so bindgen has something to parse
build.rs                 bindgen over the seam header only
bindings/seam.rs         committed snapshot; tests/snapshot.rs guards it
src/error.rs             FspError, a newtype over fsp_err_t
src/app.rs               seam bindings and pictorus_rt_bind
src/peripherals.rs       Peripherals: the table, by model I/O index
src/gpio_protocol.rs     FspPin, Ioport, FspInputPin, FspOutputPin
src/pwm_protocol.rs      FspPwm
src/adc_protocol.rs      FspAdcUnit, FspAdcChannel
src/dac_protocol.rs      FspDac
src/i2c_protocol.rs      FspI2c
src/sync.rs              EventFlag: waiting on an FSP callback with a timeout
src/buffer.rs            TransferBuffer: memory an in-flight transfer can use
examples/fsp_module.rs   staticlib — the only linkable build shape
tests/c_shim.rs          builds the C shim for the host and runs tests/c/
tests/c/                 the shim's run loop against a simulated time base
```

## Direction of control

FSP calls into Rust; Rust never overrides FSP.

```
 reset ──▸ FSP startup ──▸ R_BSP_WarmStart(POST_C)     IOPORT opened here
                              │                        
                              ▼                         
                           main() ──▸ hal_entry()
                              │
                              ▼
              rm_pictorus_app.c :: open()
                 ├─ pictorus_rt_fundamental_timestep_us()  ─▸ Rust: application crate
                 ├─ opens the time-base timer, reads its clock
                 ├─ pictorus_rt_heap_init(...)   ─────▸ Rust: application crate
                 ├─ pictorus_rt_bind(&bindings)  ─────▸ Rust: src/app.rs
                 └─ app_interface_new()          ─────▸ Rust: builds IoManager
                              │                          via Peripherals::take()
                              ▼
              rm_pictorus_app.c :: run()
                 └─ once per fundamental timestep:
                      app_interface_update(app, measured_seconds)
                                                 ─────▸ Rust: one model step
```

`run()` steps the model once per fundamental timestep. The timestep is compiled
into the application crate, which reports it through
`pictorus_rt_fundamental_timestep_us()`. To pace the model, `run()` tracks when
the next step is due. Between steps it sleeps until the next time-base tick,
checks when that tick fired, and steps once the due time has passed. Using the
tick's own time keeps the decision free of how long the core took to wake; the
model is still given the measured time. The time-base
period therefore sets the resolution of the pacing: each step lands on the first
tick at or after its due time, so steps jitter by up to one period, and a
timestep that is not a whole number of periods is still exact on average. `open()` fails with
`FSP_ERR_INVALID_RATE` if the timestep is shorter than one period, and
`FSP_ERR_INVALID_ARGUMENT` if it is zero.

A step that overruns by one or more whole timesteps is not followed by catch-up
steps: the skipped steps are counted in `missed_steps` on the control block and
the due time moves forward. `missed_ticks` counts time-base periods the loop was
too busy to observe, which with a timestep spanning several periods is not by
itself a missed deadline.

The model runs from that loop, never from the timer ISR: it allocates, may write
telemetry, and its duration is a function of the user's block diagram, so running
it at interrupt priority would make every FSP driver's latency depend on the
model.

## Indices, not names

`Peripherals` hands out wrappers by the block's position in model I/O order:

```rust,ignore
let mut p = Peripherals::take()?;
let led = p.gpio_output(0)?;   // first GPIO block in the model
let motor = p.pwm(0)?;         // first PWM block
let pot = p.adc(0)?;           // first ADC block
let wave = p.dac(0)?;          // first DAC block
let imu = p.i2c(0)?;           // first I2C peripheral
```

## ABI

`c/rm_pictorus_app.h` is compiled twice, by two toolchains that never see each
other: once here into a prebuilt static library, and once in whatever e2 studio
project imported the pack. A field added, reordered or resized between those two
builds is not a compile error on either side — it is a struct read at the wrong
offsets on a board.

`bindings/seam.rs` is a committed snapshot of the bindgen output and
`tests/snapshot.rs` fails if a fresh run disagrees. 

```sh
PICTORUS_FSP_UPDATE_SNAPSHOT=1 cargo build -p pictorus-fsp
```

Only a host build may update it, for the same reason as in `renesas-fsp-sys`:
bindgen emits layout assertions for Arm targets but not for the host, and the
assertion-free form is canonical.

`rm_pictorus_bindings_t` carries GPIO, PWM, ADC, DAC and I2C. GPIO and PWM are
typed, because the module requires IOPORT and a timer unconditionally. ADC, DAC,
I2C and every peripheral added after them arrive as `void const *` — `adc_instance_t` and
friends come from headers a project only contains when its stack selects the
matching component, and this header is reached from `hal_data.h`, so naming one
would break every project whose model does not use that peripheral. Append
rather than insert, and refresh the snapshot in the same commit.

## Building, and what a build proves

```sh
cargo test -p pictorus-fsp --all-features        # host: conversions, seam snapshot, C shim
cargo clippy -p pictorus-fsp --all-features --target thumbv8m.main-none-eabihf
cargo build -p pictorus-fsp --example fsp_module --release --all-features \
    --target thumbv8m.main-none-eabihf
```

The `fsp_module` example is the only target that proves anything about the final
object. This crate is an rlib, and under LTO an rlib holds bitcode rather than
ELF, so its float ABI, its enum-size attribute and which symbols survive are
unobservable until something links a `staticlib`. The example is also the
template a generated application follows; everything in it a real application
also needs is marked `TEMPLATE`.

Seven symbols have to be exported, and the link fails if one is missing:

```sh
nm -g libfsp_module.a | grep -E ' T (app_interface|pictorus_rt)'
```

`pictorus_rt_bind` comes from this crate. `app_interface_{new,update,free}` are
Pictorus codegen's C interface for `LibType.STATIC`, the same on every platform.
`pictorus_rt_heap_init`, `pictorus_rt_build_id` and
`pictorus_rt_fundamental_timestep_us` are emitted only by the Renesas FSP
template, and the example shows all three. The model steps once per
fundamental timestep, so the timestep the application reports has to be the one
its model clock was built with.

## Known limitations

**Pin mode is not configured, by design.** `R_IOPORT_PinCfg` is never called;
direction and pull come from the Pins tab via `pin_data.c`. A pin the user
forgot to set to Output yields a wrapper that reports success and drives
nothing, with no diagnostic available. Reminding the user belongs in the
module's Developer Assistance text.

**ADC channels are device-specific numbers.** `p_adc_channels` holds whatever
`adc_channel_t` value `hal_data.c` wrote, using the device's own `ADC_CHANNEL_n`
names, and Rust passes it to `adc_api_t::read` unexamined. The temperature
sensor is -3 on most parts and 0x61 on RA6T2, so the constants in
`renesas-fsp-sys` are not a substitute.

**Single Scan units are re-armed once per tick.** In Single Scan mode with a
software trigger, the configurator's default, one `scanStart` produces one
conversion. Each `FspAdcChannel::flush` restarts its unit's scan if it has
finished, so the model reads a scan started at the end of the previous tick.
The first tick reads before any scan has been re-armed and may see zero.
`src/adc_protocol.rs` covers the hardware-trigger case.

**`r_adc_b` units are never calibrated.** `r_adc_b` (RA6T2, RA8) refuses
`scanStart` until `calibrate` has completed, so on those parts `Peripherals::adc`
fails with `FSP_ERR_INVALID_STATE`.

**DAC blocks span two FSP instances.** A Pictorus DAC block drives two values,
but FSP gives each DAC channel its own `dac_instance_t`, so the table carries
two parallel arrays, `pp_dac_ch0` and `pp_dac_ch1`. A `NULL` entry leaves that
value unwired, which is how a part with a single DAC channel is described.
Values are raw counts passed to `dac_api_t::write` unscaled and unclamped; the
converter's resolution and data alignment are not visible through the interface
layer, so the model has to produce counts that suit the configured unit.

**I2C blocks wait for their transfers.** FSP I2C transfers complete in an ISR,
so each one spins until the driver's callback arrives, bounded by 50 ms plus
time for its length at 100 kHz. A NACK, an abort or a timeout aborts the
driver, and a failed read yields no data. Several I2C peripherals may share one
bus; the slave address comes from each block, so the instance's configured
address is never used. Bitrate comes from the configurator, and the I2C
`frequency` app param is ignored. The driver needs an interrupt priority set,
or no callback arrives and every transfer times out.

**The time base must have an interrupt priority set** in the configurator. A
blank priority allocates no vector, so the callback never fires,
`elapsed_periods` stays zero, and model time runs to the end of one timer period
and stops. `open()` checks for this and fails rather than letting it through.
