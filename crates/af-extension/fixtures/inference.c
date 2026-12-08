/* Standalone native harness for the real no-network launcher. */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define CHECK(ok) do { if (!(ok)) _exit(__LINE__); } while (0)

static void transfer(void *data, size_t size, int sending) {
    unsigned char *cursor = data;
    while (size > 0) {
        ssize_t n = sending ? write(0, cursor, size) : read(0, cursor, size);
        CHECK(n > 0);
        cursor += n;
        size -= (size_t)n;
    }
}

static void receive(char *frame, size_t cap) {
    unsigned char length[4];
    transfer(length, sizeof length, 0);
    uint32_t size = ((uint32_t)length[0] << 24) | ((uint32_t)length[1] << 16)
                    | ((uint32_t)length[2] << 8) | length[3];
    CHECK(size > 0 && size < cap);
    transfer(frame, size, 0);
    frame[size] = '\0';
    CHECK(strstr(frame, "host-only-fixture-") == NULL);
}

static void send_frame(char *frame) {
    size_t size = strlen(frame);
    unsigned char length[] = {size >> 24, size >> 16, size >> 8, size};
    transfer(length, sizeof length, 1);
    transfer(frame, size, 1);
}

static void infer(const char *token, const char *model) {
    char request[512];
    int size = snprintf(request, sizeof request,
        "{\"method\":\"req.inference\",\"params\":{\"permit\":\"%s\","
        "\"request\":{\"model\":\"%s\",\"effort\":\"low\","
        "\"messages\":[{\"role\":\"user\",\"content\":\"fixture prompt\"}],"
        "\"max_output_tokens\":12}}}", token, model);
    CHECK(size > 0 && (size_t)size < sizeof request);
    send_frame(request);
}

static void denied(char *frame, size_t cap) {
    receive(frame, cap);
    CHECK(strcmp(frame, "{\"method\":\"inference/result\",\"params\":{\"status\":\"denied\"}}") == 0);
}

int main(int argc, char **argv) {
    if (argc == 2 && strcmp(argv[1], "--probe") == 0) {
        return 0;
    }
    CHECK(argc == 3 && strcmp(argv[1], "--rpc-fd") == 0 && strcmp(argv[2], "0") == 0);
    CHECK(getenv("AFL_FIXTURE_SECRET") == NULL);
    char frame[4096];
    receive(frame, sizeof frame);
    CHECK(strstr(frame, "\"method\":\"hello\"") != NULL);
    send_frame(frame);

    receive(frame, sizeof frame);
    const char *field = "\"permits\":[\"";
    char *handle = strstr(frame, field);
    CHECK(handle != NULL);
    handle += strlen(field);
    CHECK(strspn(handle, "0123456789abcdef") == 64 && handle[64] == '"');
    char token[65];
    memcpy(token, handle, 64);
    token[64] = '\0';

    infer("stale-permit", "fixture-model");
    denied(frame, sizeof frame);
    infer(token, "wrong-model");
    denied(frame, sizeof frame);
    infer(token, "fixture-model");
    receive(frame, sizeof frame);
    const char *prefix = "{\"method\":\"inference/result\",\"params\":{\"status\":\"ok\",\"response\":";
    const size_t prefix_len = strlen(prefix);
    CHECK(strncmp(frame, prefix, prefix_len) == 0 && strlen(frame) > prefix_len + 2);
    frame[strlen(frame) - 2] = '\0';
    char result[4096];
    CHECK(snprintf(result, sizeof result, "{\"method\":\"result\",\"params\":%s}",
                   frame + prefix_len) < (int)sizeof result);
    infer(token, "fixture-model");
    denied(frame, sizeof frame);
    send_frame(result);
    CHECK(read(0, frame, 1) == 0);
    return 0;
}
