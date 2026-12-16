#include <sqlite3.h>

static sqlite3_vfs rollback_vfs;
static sqlite3_vfs *platform_vfs;

static int rollback_open(sqlite3_vfs *vfs, sqlite3_filename name,
                         sqlite3_file *file, int flags, int *out_flags) {
    (void)vfs;
    if (flags & SQLITE_OPEN_WAL) {
        // SQLite attempts this before opening the shared-memory index.
        file->pMethods = 0;
        return SQLITE_CANTOPEN_DIRTYWAL;
    }
    return platform_vfs->xOpen(platform_vfs, name, file, flags, out_flags);
}

#ifndef _MSC_VER
__attribute__((constructor))
#endif
static void register_rollback_vfs(void) {
    platform_vfs = sqlite3_vfs_find(0);
    if (platform_vfs) {
        // Preserve native locking and rollback I/O. Select this VFS only for
        // existing issue-sync databases.
        rollback_vfs = *platform_vfs;
        rollback_vfs.pNext = 0;
        rollback_vfs.zName = "af-issue-sync-rollback";
        rollback_vfs.xOpen = rollback_open;
        sqlite3_vfs_register(&rollback_vfs, 0);
    }
}

#ifdef _MSC_VER
#pragma section(".CRT$XCU", read)
__declspec(allocate(".CRT$XCU"))
void (*const af_issue_sync_vfs_init)(void) = register_rollback_vfs;
#endif
