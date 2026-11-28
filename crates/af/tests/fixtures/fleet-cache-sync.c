/* Paired CLI witness for the allocated stage before publication. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static void witness(int fd, const struct stat *metadata) {
    int saved_errno = errno;
    const char *root = getenv("AF_PAIRED_CACHE_ROOT");
    const char *marker = getenv("AF_PAIRED_SYNC_MARKER");
    if (root && marker && S_ISREG(metadata->st_mode) && metadata->st_blocks > 0) {
        char file_path[PATH_MAX];
#ifdef __APPLE__
        int resolved = fcntl(fd, F_GETPATH, file_path) == 0;
#else
        char proc_path[64];
        snprintf(proc_path, sizeof(proc_path), "/proc/self/fd/%d", fd);
        ssize_t size = readlink(proc_path, file_path, sizeof(file_path) - 1);
        int resolved = size > 0;
        if (resolved)
            file_path[size] = '\0';
#endif
        if (resolved) {
            size_t root_size = strlen(root);
            if (strncmp(file_path, root, root_size) == 0 && file_path[root_size] == '/') {
                int signal_fd = open(marker, O_WRONLY | O_CREAT | O_EXCL, 0600);
                if (signal_fd >= 0) {
                    close(signal_fd);
                    for (int tick = 0; tick < 3000 && access(marker, F_OK) == 0; ++tick)
                        usleep(10000);
                }
            }
        }
    }
    errno = saved_errno;
}

#ifdef __APPLE__
/* Both binaries stat the allocated file after Rust's F_FULLFSYNC. */
static int stage_fstat(int fd, struct stat *metadata) {
    int result = fstat(fd, metadata);
    if (result == 0)
        witness(fd, metadata);
    return result;
}

__attribute__((used, section("__DATA,__interpose")))
static const struct {
    int (*replacement)(int, struct stat *);
    int (*original)(int, struct stat *);
} interpose = {stage_fstat, fstat};
#else
int fsync(int fd) {
    int (*sync_file)(int) = dlsym(RTLD_NEXT, "fsync");
    if (!sync_file) {
        errno = ENOSYS;
        return -1;
    }
    int result = sync_file(fd);
    int saved_errno = errno;
    struct stat metadata;
    if (result == 0 && fstat(fd, &metadata) == 0)
        witness(fd, &metadata);
    errno = saved_errno;
    return result;
}
#endif
