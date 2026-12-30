// SPDX-License-Identifier: Apache-2.0
// Nacre's own code, written from what the C standard says these do
// (docs/design-posix.md 14): the files of picolibc that carry an
// acknowledgement clause are not taken.
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include "local-stdio.h"

/* One `errno`, for the program and every library of it. */
static int the_errno;

int *__errno_location(void)
{
    return &the_errno;
}

/* A shared library that has this inside has a C library of its own, and is
   refused (docs/design-shared-libraries.md 6). */
__attribute__((used, retain)) const char __nacre_libc_mark[] = "NACRE-LIBC-ONCE";

/* The flags of `fopen`'s mode: r, w or a, then any of + b x e. */
int __stdio_flags(const char *mode, int *optr)
{
    int stream, open_flags;

    switch (*mode++) {
    case 'r':
        stream = __SRD;
        open_flags = O_RDONLY;
        break;
    case 'w':
        stream = __SWR;
        open_flags = O_WRONLY | O_CREAT | O_TRUNC;
        break;
    case 'a':
        stream = __SWR;
        open_flags = O_WRONLY | O_CREAT | O_APPEND;
        break;
    default:
        errno = EINVAL;
        return 0;
    }
    for (; *mode; mode++) {
        if (*mode == '+') {
            stream |= __SRD | __SWR;
            open_flags = (open_flags & ~O_ACCMODE) | O_RDWR;
        } else if (*mode == 'x') {
            open_flags |= O_EXCL;
        }
    }
    *optr = open_flags;
    return stream;
}

/* The environment is what the start block said, and is not changed. */
extern char **environ;

char *getenv(const char *name)
{
    size_t length = strlen(name);
    for (char **entry = environ; entry && *entry; entry++)
        if (!strncmp(*entry, name, length) && (*entry)[length] == '=')
            return *entry + length + 1;
    return NULL;
}

/* There is no shell to hand a command to, and no place for a file of one's own
   making: these say so. */
int system(const char *command)
{
    if (!command)
        return 0;
    errno = ENOSYS;
    return -1;
}

char *tmpnam(char *name)
{
    (void)name;
    errno = EACCES;
    return NULL;
}

FILE *tmpfile(void)
{
    errno = EACCES;
    return NULL;
}

/* `exit` runs what `atexit` was told and then the destructors the link script
   collected, which is how the output streams are flushed. */
#define ATEXIT_MOST 32
static void (*at_exit[ATEXIT_MOST])(void);
static int at_exit_count;

int atexit(void (*function)(void))
{
    if (at_exit_count == ATEXIT_MOST)
        return -1;
    at_exit[at_exit_count++] = function;
    return 0;
}

typedef void (*hook)(void);
extern hook __init_array_start[], __init_array_end[];
extern hook __fini_array_start[], __fini_array_end[];

void __nacre_constructors(void)
{
    for (hook *at = __init_array_start; at < __init_array_end; at++)
        (*at)();
}

_Noreturn void exit(int status)
{
    while (at_exit_count)
        at_exit[--at_exit_count]();
    for (hook *at = __fini_array_end; at > __fini_array_start;)
        (*--at)();
    _exit(status);
}

_Noreturn void abort(void)
{
    _exit(134);
}

double difftime(time_t end, time_t start)
{
    return (double)(end - start);
}

/* Nothing outside a program can signal it: the handlers are what its own
   `raise` runs. */
static _sig_func_ptr handlers[NSIG];

_sig_func_ptr signal(int number, _sig_func_ptr handler)
{
    if (number <= 0 || number >= NSIG) {
        errno = EINVAL;
        return SIG_ERR;
    }
    _sig_func_ptr before = handlers[number];
    handlers[number] = handler;
    return before;
}

int raise(int number)
{
    if (number <= 0 || number >= NSIG) {
        errno = EINVAL;
        return -1;
    }
    _sig_func_ptr handler = handlers[number];
    if (handler == SIG_IGN)
        return 0;
    if (handler == SIG_DFL)
        _exit(128 + number);
    handlers[number] = SIG_DFL;
    handler(number);
    return 0;
}

/* `strerror` asks for a program's own words, by a weak name that nothing
   else defines; an undefined one is out of reach at the address a program is
   linked at. */
char *_user_strerror(int number, int internal, int *error)
{
    (void)number;
    (void)internal;
    (void)error;
    return NULL;
}
