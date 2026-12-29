/* heaptest.c: Wine 11.0's dlls/kernel32/tests/heap.c with the heap API redirected to hx.dll (redirect.h).
 * The includes match the test's own, so redirect.h lands after the inline GetProcessHeap.
 * SPDX-License-Identifier: LGPL-2.1-or-later */
#include <stdarg.h>
#include <stdlib.h>
#include <stdio.h>

#include "windef.h"
#include "winbase.h"
#include "winreg.h"
#include "winternl.h"
#include "redirect.h"
#include "kernel32/tests/heap.c"
