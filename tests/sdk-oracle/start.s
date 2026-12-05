/* SPDX-License-Identifier: GPL-3.0-or-later */
.text
.globl _start
_start:
    bl collect
    li 0,1
    li 3,0
    sc
.globl write_stdout
write_stdout:
    mr 5,4
    mr 4,3
    li 3,1
    li 0,4
    sc
    blr
