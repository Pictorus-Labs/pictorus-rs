/*
 * rm_pictorus_app.h -- the C/Rust seam for a Pictorus application hosted by FSP.
 *
 * This is the canonical copy, living in the Rust workspace, is bindgen'd by
 * `pictorus-fsp`, and is copied verbatim into the generated CMSIS pack by
 * whatever builds that pack. 
 *
 * Shape
 * -----
 * The module presents itself as an ordinary FSP module: `rm_pictorus_cfg_t`,
 * `rm_pictorus_ctrl_t`, `rm_pictorus_api_t` and `rm_pictorus_instance_t`, the
 * same four types every FSP driver has.
 *
 * Direction
 * ---------
 * FSP calls into Rust, Rust never overrides the FSP. FSP owns the reset vector, the
 * vector table, `main()` and the clock tree. The C shim shipped alongside this
 * header owns the heap buffer and the tick loop, and calls the Rust entry
 * points declared at the bottom of this file.
 *
 * What must stay true
 * -------------------
 * Every field here is part of an ABI between separately compiled artifacts: a
 * prebuilt Rust static library and C that the user's e2 studio project compiles
 * fresh. 
 *
 */

#ifndef RM_PICTORUS_APP_H
#define RM_PICTORUS_APP_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

/*
 * Only the interfaces this module unconditionally requires.
 *
 * IOPORT and the time-base timer are safe because the module description
 * `<requires>` both of them with no way to opt out, so selecting this module
 * guarantees their headers are present. Everything else is per-model and
 * reaches the bindings table as an opaque pointer instead.
 */
#include "r_ioport_api.h"
#include "r_timer_api.h"

/*
 * The generated configuration, from this module's <config> element. Lands in
 * ra_cfg/fsp_cfg/, which every FSP project has on its include path.
 */
#include "rm_pictorus_app_cfg.h"

FSP_HEADER

/* 
 * The Pictorus runtime instance, opaque on both sides of the seam. Declared
 * here rather than with the other Rust entry points below because the control
 * block holds one. 
 */
typedef struct st_AppInterface AppInterface;

/*
 * The peripherals a model is wired to.
 * Order within each array is the model's own I/O order, fixed at generation
 * time and matched by index on the Rust side.
 */
typedef struct st_rm_pictorus_bindings
{
    /* IOPORT is a singleton and it is already open by the time any of
     * this runs, from R_BSP_WarmStart(BSP_WARM_START_POST_C). */
    ioport_instance_t const * p_ioport;

    /* Timer that both paces the model and measures elapsed time.
     *
     * The timer instance must have an interrupt priority set in the
     * configurator. A blank priority allocates no vector, so the callback never
     * fires -- see the note in rm_pictorus_app.c. */
    timer_instance_t const * p_time_base;

    /* Pin identities in (port << 8) | pin form, one per GPIO block in the
     * model. Composed by the MDF from a port/pin `<option>` pair into the
     * BSP_IO_PORT_xx_PIN_yy macro, so an impossible selection is an undefined
     * identifier and fails to compile rather than misbehaving. */
    bsp_io_port_pin_t const * p_gpio_pins;
    uint8_t                   gpio_pin_count;

    /* Timers driving PWM outputs, one per PWM block. Typed, because
     * r_timer_api.h is guaranteed by the time-base requirement. Distinct from
     * p_time_base, which paces the model and is never a PWM output. */
    timer_instance_t const * const * pp_pwm;
    uint8_t                          pwm_count;

    /*
     * Peripherals below this point are optional, and reach the table as
     * `void const *`.
     *
     * Their instance types -- adc_instance_t and the rest -- come from
     * interface headers that a project only contains when its stack selects
     * the matching component. This header is reached from hal_data.h, so
     * naming one of those types here would break every project whose model
     * does not use that peripheral. The generated hal_data.c declares its
     * arrays with the real FSP types, so its own compile checks every entry,
     * and casts only where they enter this table. The Rust side casts back in
     * `Peripherals`.
     *
     * The fields are present in every project, opaque or not, so that the
     * struct has one layout. Compiling them out per model would put the
     * prebuilt library and the freshly compiled shim on different ABIs.
     */

    /* ADC inputs, one per ADC block, as parallel arrays: pp_adc[i] is the
     * adc_instance_t const * the model's i'th analog input reads, and
     * p_adc_channels[i] is the channel within that unit. Several inputs
     * commonly share one unit, in which case its pointer repeats.
     *
     * Channels are an adc_channel_t array in hal_data.c, written using the
     * device's own ADC_CHANNEL_n names and cast to int8_t const * here because
     * adc_channel_t needs r_adc_api.h. The numbering is device-specific --
     * ADC_CHANNEL_TEMPERATURE is -3 on most parts and 0x61 on RA6T2 -- and is
     * passed through to adc_api_t::read unexamined. On every Cortex-M33 and
     * Cortex-M85 part adc_channel_t is one byte under -fshort-enums and fits
     * int8_t. */
    void const * const * pp_adc;
    int8_t const *       p_adc_channels;
    uint8_t              adc_count;

    /* DAC outputs, one per DAC block, as parallel arrays: pp_dac_ch0[i] and
     * pp_dac_ch1[i] are the dac_instance_t const * the model's i'th DAC block
     * drives with its first and second value. FSP gives each DAC channel its
     * own instance, so a block's two channels are two instances.
     *
     * A NULL entry leaves that value of the block unwired, which is how a
     * part with a single DAC channel is described. Values are raw converter
     * counts, passed to dac_api_t::write unscaled. */
    void const * const * pp_dac_ch0;
    void const * const * pp_dac_ch1;
    uint8_t              dac_count;

    /* I2C buses, one per I2C peripheral of the model: pp_i2c[i] is the
     * i2c_master_instance_t const * the model's i'th I2C peripheral talks
     * through. Several peripherals may share one bus, with a device at a
     * different address on each, in which case its pointer repeats. Slave
     * addresses come from the model's blocks, not from the instance's cfg. */
    void const * const * pp_i2c;
    uint8_t              i2c_count;

    /*
     * Adding a field is an ABI change, and a silent one -- see the "What must
     * stay true" note above. Append rather than insert, and refresh
     * bindings/seam.rs in the same commit so the diff is visible.
     */
} rm_pictorus_bindings_t;

/* Configuration, generated into ra_gen/hal_data.c from the module's
 * `<declarations>`. */
typedef struct st_rm_pictorus_cfg
{
    rm_pictorus_bindings_t const * p_bindings;

    /* Heap handed to the Rust allocator.
     *
     * Different from BSP_CFG_HEAP_BYTES, which FSP uses to allocate its own C heap. 
     * Pictorus with alloc requires its own heap, passing in using p_heap.
     */
    void * p_heap;
    size_t heap_bytes;
} rm_pictorus_cfg_t;

/* Alias pointer type for rm_pictorus_instance_ctrl_t */
typedef void rm_pictorus_ctrl_t;

/* Written into ctrl->open by open() and cleared by close(). An arbitrary
 * non-zero cookie, so that a call on a .bss-zeroed or already-closed control
 * block is rejected rather than acted on. "PICT" in ASCII. */
#define RM_PICTORUS_OPEN    (0x50494354U)

typedef struct st_rm_pictorus_instance_ctrl
{
    uint32_t                  open;
    rm_pictorus_cfg_t const * p_cfg;
    AppInterface            * p_app;

    /* Which model build this is, from pictorus_rt_build_id(). Held so a
     * debugger attached to a running board can answer the question. */
    char const * p_build_id;

    /* Set by the time-base callback, cleared by the loop. */
    volatile bool     tick_pending;
    /* Time-base periods that ended while the previous one was still pending,
     * i.e. the loop was busy for a whole period. When the timestep spans
     * several periods this grows during any step longer than one period, which
     * is not a missed deadline -- see missed_steps for those. */
    volatile uint32_t missed_ticks;

    /* Software extension of the time base. The hardware counter is 16 or 32
     * bits and wraps every period; this counts the wraps. Written only by the
     * callback, read by the loop. */
    volatile uint64_t elapsed_periods;

    /* Cached from timer_api_t::infoGet at open(), because neither can change
     * without the timer being reconfigured, which only the configurator does. */
    uint32_t timer_clock_hz;
    uint32_t timer_period_counts;

    /* Whether the time base counts up or down, from timer_info_t. */
    timer_direction_t timer_direction;

    /* The model's fundamental timestep, from
     * pictorus_rt_fundamental_timestep_us() at open(). run() steps the model
     * once per timestep. */
    uint64_t timestep_us;

    /* Model steps run() skipped because a step, or something preempting the
     * loop, overran by one or more whole timesteps. Written only by the loop;
     * volatile so a debugger reads it current. */
    volatile uint32_t missed_steps;
} rm_pictorus_instance_ctrl_t;

typedef struct st_rm_pictorus_api
{
    /* Check the ABI, hand over the heap, publish the peripheral table, and
     * construct the model. Must run after FSP has brought up clocks and pins,
     * which it has by the time hal_entry() is reached. */
    fsp_err_t (* open)(rm_pictorus_ctrl_t * const p_ctrl, rm_pictorus_cfg_t const * const p_cfg);

    /* Run the model for one time step. `app_time_s` is measured elapsed time */
    fsp_err_t (* update)(rm_pictorus_ctrl_t * const p_ctrl, double app_time_s);

    /* Step the model once per fundamental timestep, at the measured time,
     * until close() clears the control block. Pacing resolution is one
     * time-base period. */
    fsp_err_t (* run)(rm_pictorus_ctrl_t * const p_ctrl);

    fsp_err_t (* close)(rm_pictorus_ctrl_t * const p_ctrl);
} rm_pictorus_api_t;

typedef struct st_rm_pictorus_instance
{
    rm_pictorus_ctrl_t      * p_ctrl;
    rm_pictorus_cfg_t const * p_cfg;
    rm_pictorus_api_t const * p_api;
} rm_pictorus_instance_t;

/* The C-side dispatch table, defined in rm_pictorus_app.c. The generated
 * hal_data.c points its rm_pictorus_instance_t at this.*/
extern const rm_pictorus_api_t g_rm_pictorus_on_rm_pictorus;

/* The Rust allocator's arena, defined in rm_pictorus_app.c and sized from the
 * generated rm_pictorus_app_cfg.h. Declared here so that the module
 * description's <declarations> can point rm_pictorus_cfg_t::p_heap at it, which
 * keeps the size in exactly one place: the GUI property. */
extern uint8_t g_rm_pictorus_heap[];

/**********************************************************************************************************************
 * Rust entry points
 *
 * Defined in libpictorus_app.a. Every one of these is called from
 * rm_pictorus_app.c, so each is a genuine undefined symbol in the objects the
 * user's project compiles.
 *********************************************************************************************************************/

/* Identifies the model build the library was generated from. Points at static
 * storage inside the library; never freed.  */
char const * pictorus_rt_build_id(void);

/* The model's fundamental timestep in microseconds: the period at which run()
 * steps it. Read once, at open(), which rejects 0 and anything shorter than one
 * time-base period. */
uint64_t pictorus_rt_fundamental_timestep_us(void);

/* Hand the Rust allocator its heap arena. Call once, before app_interface_new().
 * `p_base` must remain valid for the life of the program. */
void pictorus_rt_heap_init(void * p_base, size_t bytes);

/* Publish the peripheral table. Call once, before app_interface_new(); the
 * model's I/O wrappers are constructed from it. `p_bindings` and everything it
 * points at must remain valid for the life of the program, which the generated
 * hal_data.c satisfies by making them const globals. */
void pictorus_rt_bind(rm_pictorus_bindings_t const * p_bindings);

/* The Pictorus C-ABI library interface, emitted by codegen for LibType.STATIC. */
AppInterface * app_interface_new(void);
void           app_interface_update(AppInterface * p_app, double app_time_s);
void           app_interface_free(AppInterface * p_app);

FSP_FOOTER

#endif                                 /* RM_PICTORUS_APP_H */
