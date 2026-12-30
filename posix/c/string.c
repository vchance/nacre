// SPDX-License-Identifier: Apache-2.0
// Nacre's own code, written from what the C standard says these do
// (docs/design-posix.md 14): the files of picolibc that carry an
// acknowledgement clause are not taken.
#include <stddef.h>
#include <string.h>

/* Byte by byte. Built with -fno-builtin, or a loop here could become a call to
   the function it is the body of. */

void *memchr(const void *s, int c, size_t n)
{
    const unsigned char *at = s;
    for (; n; n--, at++)
        if (*at == (unsigned char)c)
            return (void *)at;
    return NULL;
}

int memcmp(const void *a, const void *b, size_t n)
{
    const unsigned char *x = a, *y = b;
    for (; n; n--, x++, y++)
        if (*x != *y)
            return *x < *y ? -1 : 1;
    return 0;
}

void *memcpy(void *restrict to, const void *restrict from, size_t n)
{
    unsigned char *t = to;
    const unsigned char *f = from;
    while (n--)
        *t++ = *f++;
    return to;
}

void *memset(void *to, int c, size_t n)
{
    unsigned char *t = to;
    while (n--)
        *t++ = (unsigned char)c;
    return to;
}

size_t strlen(const char *s)
{
    size_t n = 0;
    while (s[n])
        n++;
    return n;
}

char *strchr(const char *s, int c)
{
    for (;; s++) {
        if (*s == (char)c)
            return (char *)s;
        if (!*s)
            return NULL;
    }
}

int strcmp(const char *a, const char *b)
{
    const unsigned char *x = (const void *)a, *y = (const void *)b;
    while (*x && *x == *y)
        x++, y++;
    return (*x > *y) - (*x < *y);
}

int strncmp(const char *a, const char *b, size_t n)
{
    const unsigned char *x = (const void *)a, *y = (const void *)b;
    for (; n; n--, x++, y++) {
        if (*x != *y)
            return *x < *y ? -1 : 1;
        if (!*x)
            break;
    }
    return 0;
}

/* There is one locale, "C". */
int strcoll(const char *a, const char *b)
{
    return strcmp(a, b);
}

char *strcpy(char *restrict to, const char *restrict from)
{
    char *t = to;
    while ((*t++ = *from++))
        ;
    return to;
}

size_t strspn(const char *s, const char *accept)
{
    size_t n = 0;
    while (s[n] && strchr(accept, s[n]))
        n++;
    return n;
}

char *strpbrk(const char *s, const char *accept)
{
    for (; *s; s++)
        if (strchr(accept, *s))
            return (char *)s;
    return NULL;
}

char *strstr(const char *s, const char *wanted)
{
    size_t n = strlen(wanted);
    for (; *s; s++)
        if (!strncmp(s, wanted, n))
            return (char *)s;
    return n ? NULL : (char *)s;
}
