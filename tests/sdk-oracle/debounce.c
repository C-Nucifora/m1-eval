/* SPDX-License-Identifier: GPL-3.0-or-later */
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
/* Supply the clock explicitly. The filter and hysteresis declarations below
 * satisfy unused functions in the vendor header. They have no definitions;
 * any accidental call fails to link. */
#define __ECU_TYPES_H__
#define __ECU_SYSTEM_H__
#define __ECU_FILTER_H__
#define __ECU_CALCULATE_H__
#define __warn_unused_result
#define unlikely(x) (x)
typedef float f32;
typedef int32_t s32;
typedef uint32_t u32;
static u32 tick;
static u32 ticks_u32(void) {
    return tick;
}
static f32 tick_period_f32(void) {
    return 0.0009765625f;
}
typedef struct {
    int unused;
} filter_firstorder_f32_state, calculate_hysteresis_f32_state;
extern float filter_firstorder_f32(filter_firstorder_f32_state *, float, float);
extern void filter_firstorder_f32_init(filter_firstorder_f32_state *, float, float);
extern bool calculate_hysteresis_f32(calculate_hysteresis_f32_state *, float, float,
                                     float, float);
extern void calculate_hysteresis_f32_init(calculate_hysteresis_f32_state *, float,
                                          float, float, float);
#include <ecu/debounce.h>
int main(void) {
    debounce_stable_state stable = {0};
    debounce_fast_state fast = {0};
    debounce_verify_state verify = {0};
    const float threshold = 3.f / 1024.f;
    debounce_stable_init(&stable, false, threshold);
    debounce_fast_init(&fast, false, threshold);
    debounce_verify_init(&verify, false, threshold);
    const bool inputs[] = {false, true, false, true,  true,  true, true,
                           false, true, false, false, false, false};
    puts("tick,input,stable,fast,verify");
    for (tick = 0; tick < sizeof(inputs) / sizeof(inputs[0]); tick++) {
        bool x = inputs[tick];
        printf("%u,%d,%d,%d,%d\n", (unsigned)tick, x,
               debounce_stable(&stable, x, threshold),
               debounce_fast(&fast, x, threshold),
               debounce_verify(&verify, x, threshold));
    }
}
