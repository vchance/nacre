// SPDX-License-Identifier: Apache-2.0
// Nacre's own, written from what POSIX says these are. `dlopen` finds what was
// handed to the program when it was started, and loads nothing
// (docs/design-shared-libraries.md 7).
#ifndef _DLFCN_H_
#define _DLFCN_H_

#define RTLD_LAZY 1
#define RTLD_NOW 2
#define RTLD_LOCAL 0
#define RTLD_GLOBAL 0x100
#define RTLD_DEFAULT ((void *)0)

void *dlopen(const char *file, int mode);
void *dlsym(void *restrict handle, const char *restrict name);
char *dlerror(void);
int dlclose(void *handle);

#endif
