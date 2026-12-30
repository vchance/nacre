// SPDX-License-Identifier: Apache-2.0
// A Lua module in C, built as a shared library for the test of
// docs/design-shared-libraries.md stage 1. Nacre's own. It takes from the
// program what a library takes: Lua's functions, the C library's, its one
// `errno`, and a start function of its own that is run before `main`.
#include <errno.h>
#include <math.h>
#include <stdlib.h>
#include <string.h>

#include "lauxlib.h"
#include "lua.h"

/* Volatile, so that the compiler cannot run the start function itself. */
static volatile int started;
static const char *const words[] = { "shorter", "longer" };

__attribute__((constructor)) static void start(void)
{
    started++;
}

/* norm(x, y): the length, and which of the two is longer, as a word. */
static int norm(lua_State *L)
{
    double x = luaL_checknumber(L, 1), y = luaL_checknumber(L, 2);
    char *word = malloc(16);
    if (!word)
        return luaL_error(L, "%s", strerror(errno));
    strcpy(word, words[x < y]);
    lua_pushnumber(L, sqrt(pow(x, 2) + pow(y, 2)));
    lua_pushstring(L, word);
    free(word);
    return 2;
}

/* How often the start function ran, and the `errno` a call of the program's
   left. */
static int state(lua_State *L)
{
    errno = 0;
    strtod("1e999999", NULL);
    lua_pushinteger(L, started);
    lua_pushboolean(L, errno == ERANGE);
    return 2;
}

static const luaL_Reg functions[] = { { "norm", norm }, { "state", state }, { NULL, NULL } };

int luaopen_vector(lua_State *L)
{
    luaL_newlib(L, functions);
    return 1;
}
