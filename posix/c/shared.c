// SPDX-License-Identifier: Apache-2.0
// What an ordinary program calls of C that Lua does not, for the shared C
// library (docs/design-shared-libraries.md, stage 2). Written from
// what the C standard says these do, over picolibc's `vfprintf`.
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include <stdio-bufio.h>
#include <stdlib.h>

#include "local-stdio.h"

int vsnprintf(char *s, size_t n, const char *fmt, va_list ap)
{
    struct __file_str f = FDEV_SETUP_STRING_WRITE(s, FDEV_STRING_WRITE_END(s, n));
    int i = vfprintf(&f.file, fmt, ap);

    if (n)
        *f.pos = '\0';
    return i;
}

int vsprintf(char *s, const char *fmt, va_list ap)
{
    return vsnprintf(s, SIZE_MAX, fmt, ap);
}

int sprintf(char *s, const char *fmt, ...)
{
    va_list ap;

    va_start(ap, fmt);
    int i = vsnprintf(s, SIZE_MAX, fmt, ap);
    va_end(ap);
    return i;
}

int vprintf(const char *fmt, va_list ap)
{
    return vfprintf(stdout, fmt, ap);
}

int printf(const char *fmt, ...)
{
    va_list ap;

    va_start(ap, fmt);
    int i = vfprintf(stdout, fmt, ap);
    va_end(ap);
    return i;
}

#undef fputc
int fputc(int c, FILE *stream)
{
    if ((stream->flags & __SWR) == 0)
        return EOF;
    if (stream->put((char) c, stream) < 0) {
        stream->flags |= __SERR;
        return EOF;
    }
    return (unsigned char) c;
}

#undef putchar
int putchar(int c)
{
    return fputc(c, stdout);
}

int puts(const char *s)
{
    return fputs(s, stdout) < 0 || fputc('\n', stdout) < 0 ? EOF : 0;
}

char *strcat(char *to, const char *from)
{
    strcpy(to + strlen(to), from);
    return to;
}

/* Only what changes nothing: there is no `exec` to close a descriptor at, and
   no flag of an open file that could be changed. */
int fcntl(int fd, int command, ...)
{
    (void) fd;
    if (command == F_GETFD || command == F_SETFD || command == F_GETFL)
        return 0;
    errno = EINVAL;
    return -1;
}

/* The Rust library has one, which it keeps to itself. */
void *memmove(void *to, const void *from, size_t bytes)
{
    unsigned char *d = to;
    const unsigned char *s = from;

    if ((uintptr_t) d <= (uintptr_t) s)
        while (bytes--)
            *d++ = *s++;
    else
        while (bytes--)
            d[bytes] = s[bytes];
    return to;
}

int fileno(FILE *stream)
{
    if ((stream->flags & __SBUF) == 0) {
        errno = EBADF;
        return -1;
    }
    return (int) (intptr_t) ((struct __file_bufio *) stream)->ptr;
}

void perror(const char *said)
{
    const char *why = strerror(errno);

    if (said && *said) {
        fputs(said, stderr);
        fputs(": ", stderr);
    }
    fputs(why, stderr);
    fputc('\n', stderr);
}

char *strrchr(const char *s, int c)
{
    const char *found = 0;

    do
        if (*s == (char) c)
            found = s;
    while (*s++);
    return (char *) found;
}
