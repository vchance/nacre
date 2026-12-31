// SPDX-License-Identifier: Apache-2.0
// `stat`, the reading of folders and `truncate`, over what posix/libc does. Nacre's own:
// the structures of C are laid out here and nowhere else.
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

/* As posix/libc/src/fd.rs has it. */
struct nacre_stat {
    uint64_t folder, bytes, links, number, write;
};
int __nacre_stat(const char *path, struct nacre_stat *out);
int __nacre_fstat(int fd, struct nacre_stat *out);
/* 1 and the next name, 0 at the end, -1 with `errno`. */
int __nacre_readdir(int fd, char name[256], uint64_t *folder);
int __nacre_rewinddir(int fd);

static int fill(const struct nacre_stat *from, struct stat *out)
{
    memset(out, 0, sizeof *out);
    out->st_ino = from->number;
    out->st_mode = from->folder ? S_IFDIR | S_IRUSR | S_IXUSR : S_IFREG | S_IRUSR;
    if (from->write)
        out->st_mode |= S_IWUSR;
    out->st_nlink = from->links;
    out->st_size = (off_t)from->bytes;
    /* The C library gives each open stream a buffer of this size, out of the
       program's memory. */
    out->st_blksize = 4096;
    out->st_blocks = (long)((from->bytes + 511) / 512);
    return 0;
}

int stat(const char *path, struct stat *out)
{
    struct nacre_stat found;
    return __nacre_stat(path, &found) ? -1 : fill(&found, out);
}

/* There are no symbolic links. */
int lstat(const char *path, struct stat *out)
{
    return stat(path, out);
}

int fstat(int fd, struct stat *out)
{
    struct nacre_stat found;
    if (fd >= 0 && fd < 3) {
        memset(out, 0, sizeof *out);
        out->st_mode = S_IFCHR | S_IRUSR | S_IWUSR;
        out->st_nlink = 1;
        return 0;
    }
    return __nacre_fstat(fd, &found) ? -1 : fill(&found, out);
}

struct nacre_dir {
    int fd;
    struct dirent entry;
};

DIR *opendir(const char *path)
{
    int fd = open(path, O_RDONLY | O_DIRECTORY);
    DIR *dir;
    if (fd < 0)
        return NULL;
    dir = malloc(sizeof *dir);
    if (!dir) {
        close(fd);
        errno = ENOMEM;
        return NULL;
    }
    dir->fd = fd;
    return dir;
}

struct dirent *readdir(DIR *dir)
{
    uint64_t folder;
    if (__nacre_readdir(dir->fd, dir->entry.d_name, &folder) <= 0)
        return NULL;
    /* Nobody has been told a number for it. */
    dir->entry.d_ino = 1;
    dir->entry.d_type = folder ? DT_DIR : DT_REG;
    return &dir->entry;
}

void rewinddir(DIR *dir)
{
    __nacre_rewinddir(dir->fd);
}

int closedir(DIR *dir)
{
    int fd = dir->fd;
    free(dir);
    return close(fd);
}

int truncate(const char *path, off_t size)
{
    int fd = open(path, O_WRONLY);
    int done, error;
    if (fd < 0)
        return -1;
    done = ftruncate(fd, size);
    error = errno;
    close(fd);
    errno = error;
    return done;
}
