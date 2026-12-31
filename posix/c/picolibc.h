#pragma once
#define __FAST_STRCMP 1
/* `fread` and `fwrite` move a large piece in one call. Without it a stream
   that was made unbuffered writes one call for each byte. */
#define __FAST_BUFIO 1
#define __HAVE_BUILTIN_MUL_OVERFLOW 1
#define __GLOBAL_ERRNO 1
/* `errno` is reached through a function (c/process.c), so that a shared library
   built today need not be built again when there are threads
   (docs/design-shared-libraries.md 9). */
#define __PICOLIBC_ERRNO_FUNCTION __errno_location
#define __TINY_STDIO 1
#define __SINGLE_THREAD 1
#define __ASSERT_VERBOSE 1
#define __IO_DEFAULT 'd'
#define __IO_LONG_LONG 1
#define __IO_C99_FORMATS 1
#define __IO_FLOAT_EXACT 1
#define __IO_POS_ARGS 1
#define __HAVE_BITFIELDS_IN_PACKED_STRUCTS 1
#define __HAVE_CC_INHIBIT_LOOP_TO_LIBCALL 1
#define __HAVE_COMPLEX 1
#define __IEEEFP_FUNCS 1
#define __IEEE_LIBM 1
#define _ATEXIT_DYNAMIC_ALLOC 1
#define __ELIX_LEVEL 4
#define __OBSOLETE_MATH_FLOAT 0
#define __OBSOLETE_MATH_DOUBLE 0
#define _NEWLIB_VERSION "4.3.0"
#define __NEWLIB_VERSION__ "4.3.0"
#define __NEWLIB__ 4
#define __NEWLIB_MINOR__ 3
#define __NEWLIB_PATCHLEVEL__ 0
#define _PICOLIBC__ 1
#define _PICOLIBC_MINOR__ 8
#define _PICOLIBC_VERSION "1.8.12"
#define __PICOLIBC__ 1
#define __PICOLIBC_MINOR__ 8
#define __PICOLIBC_PATCHLEVEL__ 12
#define __PICOLIBC_VERSION__ "1.8.12"
