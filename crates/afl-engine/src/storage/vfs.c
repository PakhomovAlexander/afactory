/*
 * Keep the directory anchor in the pager's path. Delegate file I/O,
 * POSIX locks and live shared memory to SQLite's Unix VFS, which uses
 * O_NOFOLLOW on the main, journal, WAL and SHM leaves.
 */
#include <inttypes.h>
#include <stddef.h>
#include <sqlite3.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#include "afl_unix_file.h"

#define PROBE_WAL_MAX_BYTES (256 * 1024 * 1024)
#define PROBE_INDEX_PAGES 128
#define PROBE_INDEX_PAGE_BYTES 32768

typedef struct {
    sqlite3_io_methods methods;
    const sqlite3_io_methods *real;
    sqlite3_filename path;
    sqlite3_int64 size;
    void *index[PROBE_INDEX_PAGES];
} MainFile;

static sqlite3_vfs anchored, probe;
static sqlite3_vfs *unix_vfs;

static size_t extra_offset(void)
{
    size_t align = _Alignof(MainFile);
    return ((size_t)unix_vfs->szOsFile + align - 1) / align * align;
}

static MainFile *main_file(sqlite3_file *file)
{
    return (MainFile *)((char *)file + extra_offset());
}

static int anchored_path(sqlite3_vfs *vfs, const char *path, int size, char *out)
{
#if defined(__APPLE__)
    static const char prefix[] = "/.vol/";
#else
    static const char prefix[] = "/proc/self/fd/";
#endif
    (void)vfs;
    if (strncmp(path, prefix, sizeof(prefix) - 1) != 0)
        return SQLITE_CANTOPEN;

    const char *component = path + sizeof(prefix) - 1;
    const char *slash = component + strspn(component, "0123456789");
    if (slash == component || *slash != '/')
        return SQLITE_CANTOPEN;
#if defined(__APPLE__)
    component = slash + 1;
    slash = component + strspn(component, "0123456789");
    if (slash == component || *slash != '/')
        return SQLITE_CANTOPEN;
#endif

    const char *name = slash + 1;
    size_t len = strlen(path);
    if (!*name || strchr(name, '/') || !strcmp(name, ".") || !strcmp(name, "..")
        || size <= 0 || len >= (size_t)size)
        return SQLITE_CANTOPEN;

    memcpy(out, path, len + 1);
    return SQLITE_OK;
}

static int private_file(const struct stat *st)
{
    return S_ISREG(st->st_mode) && st->st_nlink == 1
        && st->st_uid == geteuid() && (st->st_mode & 07077) == 0;
}

static int matches_identity(sqlite3_filename path, const char *parameter, uintmax_t value)
{
    const char *expected = sqlite3_uri_parameter(path, parameter);
    char actual[3 * sizeof(value) + 1];
    snprintf(actual, sizeof(actual), "%" PRIuMAX, value);
    return expected != NULL && strcmp(expected, actual) == 0;
}

static int admitted_main(sqlite3_filename path, const struct stat *st)
{
    return private_file(st)
        && matches_identity(path, "afl_device", (uintmax_t)st->st_dev)
        && matches_identity(path, "afl_inode", (uintmax_t)st->st_ino);
}

static int current_main(sqlite3_filename path)
{
    struct stat st;
    return lstat(path, &st) == 0 && admitted_main(path, &st);
}

static int live_map(sqlite3_file *file, int page, int size, int extend, void volatile **out)
{
    MainFile *main = main_file(file);
    if (!current_main(main->path))
        return SQLITE_READONLY_DBMOVED;
    return main->real->xShmMap(file, page, size, extend, out);
}

/* SQLite rebuilds its normal WAL index here. This probe never opens the
 * source SHM and never publishes a reader mark or acquires a WAL lock.
 * Rust discards the result if the main or WAL changed during the probe. */
static int probe_map(sqlite3_file *file, int page, int size, int extend, void volatile **out)
{
    MainFile *main = main_file(file);
    *out = NULL;
    if (page < 0 || page >= PROBE_INDEX_PAGES || size != PROBE_INDEX_PAGE_BYTES)
        return SQLITE_IOERR_SHMSIZE;
    if (main->index[page] == NULL && extend) {
        main->index[page] = calloc(1, (size_t)size);
        if (main->index[page] == NULL)
            return SQLITE_NOMEM;
    }
    *out = main->index[page];
    return SQLITE_OK;
}

static int probe_lock(sqlite3_file *file, int offset, int count, int flags)
{
    (void)file;
    (void)offset;
    (void)count;
    (void)flags;
    return SQLITE_OK;
}

static void probe_barrier(sqlite3_file *file)
{
    (void)file;
}

static int probe_unmap(sqlite3_file *file, int delete)
{
    MainFile *main = main_file(file);
    (void)delete;
    for (int page = 0; page < PROBE_INDEX_PAGES; ++page) {
        free(main->index[page]);
        main->index[page] = NULL;
    }
    return SQLITE_OK;
}

static int probe_wal_size(sqlite3_file *file, sqlite3_int64 *size)
{
    *size = main_file(file)->size;
    return SQLITE_OK;
}

static int probe_delete(sqlite3_vfs *vfs, const char *path, int sync)
{
    (void)vfs;
    (void)path;
    (void)sync;
    return SQLITE_READONLY;
}

static int anchored_open(sqlite3_vfs *vfs, sqlite3_filename path,
                         sqlite3_file *file, int flags, int *out_flags)
{
    const int is_main = (flags & SQLITE_OPEN_MAIN_DB) != 0;
    const int is_sidecar = (flags & (SQLITE_OPEN_WAL | SQLITE_OPEN_MAIN_JOURNAL)) != 0;
    file->pMethods = NULL;
    if (!is_main && !is_sidecar) {
        if (vfs == &probe)
            return SQLITE_CANTOPEN;
        return unix_vfs->xOpen(vfs, path, file, flags, out_flags);
    }

    sqlite3_filename db = sqlite3_filename_database(path);
    if (!current_main(db))
        return SQLITE_CANTOPEN;
    if (vfs == &probe) {
        if (flags & SQLITE_OPEN_MAIN_JOURNAL)
            return SQLITE_CANTOPEN;
        flags &= ~(SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE);
        flags |= SQLITE_OPEN_READONLY;
    }

    int rc = unix_vfs->xOpen(vfs, path, file, flags, out_flags);
    if (rc != SQLITE_OK)
        return rc;

    /* Read the actual descriptor, including when Unix reuses a previously
     * opened descriptor to preserve this process's POSIX locks. */
    int fd;
    struct stat st;
    memcpy(&fd, (const char *)file + offsetof(afl_unix_file, h), sizeof(fd));
    if (fstat(fd, &st) != 0 || !private_file(&st)
        || (is_main && !admitted_main(path, &st)) || !current_main(db)) {
        file->pMethods->xClose(file);
        file->pMethods = NULL;
        return SQLITE_CANTOPEN;
    }

    /* An immutable connection does not report the on-disk journal mode.
     * Read the two database format bytes through the descriptor we checked. */
    if (is_main && sqlite3_uri_boolean(path, "immutable", 0)) {
        unsigned char version[2];
        rc = file->pMethods->xRead(file, version, sizeof(version), 18);
        if (rc != SQLITE_OK || version[0] != 2 || version[1] != 2) {
            file->pMethods->xClose(file);
            file->pMethods = NULL;
            return SQLITE_NOTADB;
        }
    }

    if (vfs == &probe && (flags & SQLITE_OPEN_WAL)) {
        if (st.st_size > PROBE_WAL_MAX_BYTES) {
            file->pMethods->xClose(file);
            file->pMethods = NULL;
            return SQLITE_NOTADB;
        }
        MainFile *wal = main_file(file);
        wal->size = st.st_size;
        wal->methods = *file->pMethods;
        wal->methods.xFileSize = probe_wal_size;
        file->pMethods = &wal->methods;
    }

    if (is_main) {
        MainFile *main = main_file(file);
        memset(main, 0, sizeof(*main));
        main->path = path;
        main->real = file->pMethods;
        main->methods = *file->pMethods;
        if (vfs == &probe) {
            main->methods.xShmMap = probe_map;
            main->methods.xShmLock = probe_lock;
            main->methods.xShmBarrier = probe_barrier;
            main->methods.xShmUnmap = probe_unmap;
        } else if (main->methods.xShmMap != NULL) {
            main->methods.xShmMap = live_map;
        }
        file->pMethods = &main->methods;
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
    /* SQLite places multiple file objects in one allocation. Keep each
     * object aligned, including those that follow an AFL file object. */
    anchored.szOsFile = (int)(extra_offset() + sizeof(MainFile));
    anchored.zName = "afl-anchored";
    anchored.pNext = NULL;
    anchored.xFullPathname = anchored_path;
    anchored.xOpen = anchored_open;
    probe = anchored;
    probe.zName = "afl-probe";
    probe.xDelete = probe_delete;
    sqlite3_vfs_register(&anchored, 0);
    sqlite3_vfs_register(&probe, 0);
}
