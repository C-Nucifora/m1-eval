/* SPDX-License-Identifier: GPL-3.0-or-later */
typedef unsigned int u32;
typedef int s32;

/* Only the SDK's valid-index inline accessors are exercised. The ELF links
 * the SDK's own common symbol for the switch bank. */
#define __ECU_SYSTEM_H__
#define __ECU_UTIL_H__
#define TPRINTF_RA(...) __builtin_trap()
#define err_bad_index() __builtin_trap()
#include <ecu/switch.h>

extern float mpse_prf(float);
extern float mpse_tmf(float, float, float, float);
extern float mpse_solve(u32, float, float, float, float, float, float, float, float,
                        float, float, float);
extern float tc_calculate_co(void);
extern float tc_calculate_tp(float, float);
extern void write_stdout(const char *, unsigned);

/* Explicit TC package inputs in the original SDK object's declared types. */
float Ambient__Pressure__Value = 100000.f;
float Boost__Pressure__Value = 105000.f;
float Inlet__Air__Temperature__Value = 20.f;
float Inlet__Manifold__Crossover__Area_Factor = 0.001f;
float Inlet__Manifold__Pressure__Bank_1__Value = 80000.f;
float Inlet__Manifold__Pressure__Bank_2__Value = 65000.f;
float Inlet__Manifold__Pressure__Modelled = 78000.f;
float Inlet__Manifold__Pumping_Gain = 0.5f;
float Inlet__Mass_Flow__Modelled = 0.02f;
float Throttle__Mass_Flow__Area_Factor = 0.001f;
s32 Throttle__Count = 1;

static void emit(const char *name, u32 bits) {
    static const char hex[] = "0123456789abcdef";
    char text[10];
    unsigned length = 0;
    while (name[length])
        ++length;
    write_stdout(name, length);
    text[0] = '\t';
    for (unsigned i = 0; i < 8; ++i)
        text[1 + i] = hex[(bits >> (28 - 4 * i)) & 15];
    text[9] = '\n';
    write_stdout(text, sizeof text);
}
static void number(const char *name, float value) {
    union {
        float number;
        u32 bits;
    } v = {.number = value};
    emit(name, v.bits);
}
static float solve(u32 n, float map) {
    return mpse_solve(n, 0.01f, 100000.f, 20.f, map, 25.f, 0.001f, 0.002f, 0.01f, 0.f,
                      0.02f, 0.5f);
}
static __attribute__((noinline)) void set_switch_63(s32 v) {
    switch_set(63, v);
}
static __attribute__((noinline)) s32 get_switch_63(void) {
    return switch_get(63);
}

void collect(void) {
    number("MPSE.PressureRatioFactor 0", mpse_prf(0.f));
    number("MPSE.PressureRatioFactor 0.25", mpse_prf(0.25f));
    number("MPSE.PressureRatioFactor 0.5", mpse_prf(0.5f));
    number("MPSE.PressureRatioFactor 0.528", mpse_prf(0.528f));
    /* Adjacent binary32 inputs around the observed branch boundary. */
    number("MPSE.PressureRatioFactor 0x3f073d79", mpse_prf(0x1.0e7af2p-1f));
    number("MPSE.PressureRatioFactor 0x3f073d7a", mpse_prf(0x1.0e7af4p-1f));
    number("MPSE.PressureRatioFactor 0x3f073d7b", mpse_prf(0x1.0e7af6p-1f));
    number("MPSE.PressureRatioFactor 0.529", mpse_prf(0.529f));
    number("MPSE.PressureRatioFactor 0.75", mpse_prf(0.75f));
    number("MPSE.PressureRatioFactor 0.9", mpse_prf(0.9f));
    number("MPSE.PressureRatioFactor 0.99", mpse_prf(0.99f));
    number("MPSE.PressureRatioFactor 1", mpse_prf(1.f));
    number("MPSE.ThrottleMassFlow low", mpse_tmf(30000.f, 100000.f, 20.f, 0.001f));
    number("MPSE.ThrottleMassFlow forward", mpse_tmf(80000.f, 100000.f, 20.f, 0.001f));
    number("MPSE.ThrottleMassFlow forward heated",
           mpse_tmf(80000.f, 100000.f, 40.f, 0.001f));
    number("MPSE.ThrottleMassFlow forward negative area",
           mpse_tmf(80000.f, 100000.f, 20.f, -0.001f));
    number("MPSE.ThrottleMassFlow near equilibrium",
           mpse_tmf(99000.f, 100000.f, 20.f, 0.001f));
    number("MPSE.ThrottleMassFlow equal pressure",
           mpse_tmf(100000.f, 100000.f, 20.f, 0.001f));
    number("MPSE.ThrottleMassFlow reverse", mpse_tmf(110000.f, 100000.f, 20.f, 0.001f));
    number("MPSE.ThrottleMassFlow negative area",
           mpse_tmf(70000.f, 100000.f, 0.f, -0.001f));
    float first = solve(1, 80000.f);
    number("MPSE.Solve single step", first);
    number("MPSE.Solve zero elapsed time",
           mpse_solve(1, 0.f, 100000.f, 20.f, 80000.f, 25.f, 0.001f, 0.002f, 0.01f, 0.f,
                      0.02f, 0.5f));
    number("MPSE.Solve zero gain", mpse_solve(1, 0.01f, 100000.f, 20.f, 80000.f, 25.f,
                                              0.001f, 0.002f, 0.01f, 0.f, 0.02f, 0.f));
    number("MPSE.Solve four substeps", solve(4, 80000.f));
    number("MPSE.Solve subsequent step", solve(1, first));

    number("TC.TP single throttle", tc_calculate_tp(80000.f, 0.04f));
    number("TC.TP single throttle half flow", tc_calculate_tp(80000.f, 0.02f));
    number("TC.CO single throttle", tc_calculate_co());
    Throttle__Count = 2;
    number("TC.TP two throttles", tc_calculate_tp(80000.f, 0.04f));
    number("TC.CO unequal banks", tc_calculate_co());
    Inlet__Manifold__Crossover__Area_Factor = 0.f;
    number("TC.CO unequal banks zero area", tc_calculate_co());
    Inlet__Manifold__Crossover__Area_Factor = 0.001f;
    Inlet__Manifold__Pressure__Bank_1__Value = 60000.f;
    number("TC.CO reversed banks", tc_calculate_co());
    Inlet__Manifold__Pressure__Bank_1__Value = Inlet__Manifold__Pressure__Bank_2__Value;
    number("TC.CO equal banks", tc_calculate_co());

    emit("Switch.Get ELF initial 0", (u32)switch_get(0));
    emit("Switch.Get ELF initial 63", (u32)get_switch_63());
    switch_set(0, 0x12345678);
    set_switch_63(-17);
    emit("Switch.Get independent index 0", (u32)switch_get(0));
    emit("Switch.Get second call site 63", (u32)get_switch_63());
    set_switch_63(42);
    emit("Switch.Get after overwrite 63", (u32)get_switch_63());
}
