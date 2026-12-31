// SPDX-License-Identifier: Apache-2.0
// A Lua module in C for the tests of the folders a program is handed
// (docs/design-posix.md 8.1): Lua itself neither lists a folder, asks what a
// path is, makes a folder nor syncs a file. Nacre's own.
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#include "lauxlib.h"
#include "lua.h"

static int failed(lua_State *L)
{
    int error = errno;
    lua_pushnil(L);
    lua_pushstring(L, strerror(error));
    return 2;
}

/* list(path): the names, a folder's with a `/`, in the order they come. */
static int list(lua_State *L)
{
    const char *path = luaL_checkstring(L, 1);
    DIR *dir = opendir(path);
    struct dirent *entry;
    int n = 0;
    if (!dir)
        return failed(L);
    lua_newtable(L);
    errno = 0;
    while ((entry = readdir(dir))) {
        lua_pushfstring(L, "%s%s", entry->d_name, entry->d_type == DT_DIR ? "/" : "");
        lua_rawseti(L, -2, ++n);
    }
    if (errno) {
        int error = errno;
        closedir(dir);
        errno = error;
        return failed(L);
    }
    closedir(dir);
    return 1;
}

/* stat(path): "dir" or "file", and the size. */
static int describe(lua_State *L)
{
    struct stat found;
    if (stat(luaL_checkstring(L, 1), &found))
        return failed(L);
    lua_pushstring(L, S_ISDIR(found.st_mode) ? "dir" : "file");
    lua_pushinteger(L, (lua_Integer)found.st_size);
    return 2;
}

/* true, or nil and why. */
static int done(lua_State *L, int result)
{
    if (result)
        return failed(L);
    lua_pushboolean(L, 1);
    return 1;
}

static int make(lua_State *L)
{
    return done(L, mkdir(luaL_checkstring(L, 1), 0777));
}

static int removedir(lua_State *L)
{
    return done(L, rmdir(luaL_checkstring(L, 1)));
}

static int unlinked(lua_State *L)
{
    return done(L, unlink(luaL_checkstring(L, 1)));
}

static int shorten(lua_State *L)
{
    return done(L, truncate(luaL_checkstring(L, 1), (off_t)luaL_checkinteger(L, 2)));
}

/* sync(path): what the program has written is on the drive. */
static int synced(lua_State *L)
{
    int fd = open(luaL_checkstring(L, 1), O_RDONLY);
    int result;
    if (fd < 0)
        return failed(L);
    result = done(L, fsync(fd));
    close(fd);
    return result;
}

static const luaL_Reg functions[] = {
    { "list", list }, { "stat", describe }, { "mkdir", make }, { "rmdir", removedir },
    { "unlink", unlinked }, { "truncate", shorten }, { "sync", synced }, { NULL, NULL }
};

int luaopen_dir(lua_State *L)
{
    luaL_newlib(L, functions);
    return 1;
}
