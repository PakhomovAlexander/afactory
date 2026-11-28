/* Linux paired CLI witness. Intercept a successful fsync on a fleet cache file. */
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

int fsync(int fd) {
    int (*sync_file)(int) = dlsym(RTLD_NEXT, "fsync");
    if (!sync_file) {
        errno = ENOSYS;
        return -1;
    }
    int result = sync_file(fd);
    int saved_errno = errno;
    const char *root = getenv("AF_PAIRED_CACHE_ROOT");
    const char *marker = getenv("AF_PAIRED_SYNC_MARKER");
    struct stat metadata;
    if (result == 0 && root && marker && fstat(fd, &metadata) == 0 && S_ISREG(metadata.st_mode)) {
        char proc_path[64];
        char file_path[PATH_MAX];
        snprintf(proc_path, sizeof(proc_path), "/proc/self/fd/%d", fd);
        ssize_t size = readlink(proc_path, file_path, sizeof(file_path) - 1);
        if (size > 0) {
            file_path[size] = '\0';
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
    return result;
}
