/*
 * Keep the fd-relative path in SQLite's pager. The Unix VFS supplies all
 * file I/O, including POSIX locks and shared memory, and opens the final
 * database, journal, WAL and SHM entries with O_NOFOLLOW.
 */
#include <inttypes.h>
#include <sqlite3.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>

static sqlite3_vfs anchored;
static sqlite3_vfs *unix_vfs;

static int anchored_path(sqlite3_vfs *vfs, const char *path, int size, char *out)
{
    static const char prefix[] = "/proc/self/fd/";
    (void)vfs;
    if (strncmp(path, prefix, sizeof(prefix) - 1) != 0)
        return SQLITE_CANTOPEN;

    const char *fd = path + sizeof(prefix) - 1;
    const char *slash = fd + strspn(fd, "0123456789");
    if (slash == fd || *slash != '/')
        return SQLITE_CANTOPEN;

    const char *name = slash + 1;
    size_t len = strlen(path);
    if (!*name || strchr(name, '/') || !strcmp(name, ".") || !strcmp(name, "..")
        || size <= 0 || len >= (size_t)size)
        return SQLITE_CANTOPEN;

    memcpy(out, path, len + 1);
    return SQLITE_OK;
}

static int matches_identity(sqlite3_filename path, const char *parameter, uintmax_t value)
{
    const char *expected = sqlite3_uri_parameter(path, parameter);
    char actual[3 * sizeof(value) + 1];
    snprintf(actual, sizeof(actual), "%" PRIuMAX, value);
    return expected != NULL && strcmp(expected, actual) == 0;
}

static int anchored_open(sqlite3_vfs *vfs, sqlite3_filename path,
                         sqlite3_file *file, int flags, int *out_flags)
{
    if (!(flags & SQLITE_OPEN_MAIN_DB))
        return unix_vfs->xOpen(vfs, path, file, flags, out_flags);

    struct stat before, after;
    file->pMethods = NULL;
    if (lstat(path, &before) != 0 || !S_ISREG(before.st_mode)
        || !matches_identity(path, "afl_device", before.st_dev)
        || !matches_identity(path, "afl_inode", before.st_ino))
        return SQLITE_CANTOPEN;

    int rc = unix_vfs->xOpen(vfs, path, file, flags, out_flags);
    if (rc != SQLITE_OK)
        return rc;

    /* Ask the Unix VFS to compare its open file with the anchored entry. */
    int moved = 0;
    if (file->pMethods->xFileControl(file, SQLITE_FCNTL_HAS_MOVED, &moved) != SQLITE_OK
        || moved || lstat(path, &after) != 0 || !S_ISREG(after.st_mode)
        || before.st_dev != after.st_dev || before.st_ino != after.st_ino) {
        file->pMethods->xClose(file);
        file->pMethods = NULL;
        return SQLITE_CANTOPEN;
    }
    return SQLITE_OK;
}

__attribute__((constructor))
static void register_anchored_vfs(void)
{
    unix_vfs = sqlite3_vfs_find("unix");
    if (unix_vfs == NULL)
        return;

    anchored = *unix_vfs;
    anchored.zName = "afl-anchored";
    anchored.pNext = NULL;
    anchored.xFullPathname = anchored_path;
    anchored.xOpen = anchored_open;
    sqlite3_vfs_register(&anchored, 0);
}
