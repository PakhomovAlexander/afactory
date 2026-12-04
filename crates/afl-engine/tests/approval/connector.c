#include <stdint.h>
#include <string.h>
#include <unistd.h>

static int read_frame(int fd, char *buffer, uint8_t header[4]) {
    uint32_t size = 0;
    for (int i = 0; i < 4; i++) {
        if (read(fd, &header[i], 1) != 1) return 0;
        size = (size << 8) | header[i];
    }
    if (size == 0 || size >= 4096) return 0;
    for (uint32_t i = 0; i < size; i++) {
        if (read(fd, &buffer[i], 1) != 1) return 0;
    }
    buffer[size] = 0;
    return (int)size;
}

int main(int argc, char **argv) {
    char buffer[4096];
    uint8_t header[4];
    if (argc != 3 || strcmp(argv[1], "--rpc-fd") || strcmp(argv[2], "0")) return 1;
    int hello = read_frame(0, buffer, header);
    if (!hello || !strstr(buffer, "\"method\":\"hello\"")) return 2;
    if (write(0, header, 4) != 4 || write(0, buffer, hello) != hello) return 3;
    if (!read_frame(0, buffer, header) || !strstr(buffer, "@std/notify@1.send@1") ||
        !strstr(buffer, "\"message\":\"fixture\"")) return 4;
    const char result[] = "{\"method\":\"result\",\"params\":{}}";
    const uint8_t result_header[] = {0, 0, 0, sizeof(result) - 1};
    if (write(0, result_header, 4) != 4 ||
        write(0, result, sizeof(result) - 1) != sizeof(result) - 1) return 5;
    return 0;
}
