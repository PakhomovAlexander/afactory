#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

#define CHECK(condition) do { if (!(condition)) _exit(__LINE__); } while (0)

static void transfer(void *buffer, size_t size, int writing) {
    char *cursor = buffer;
    while (size) {
        ssize_t moved = writing ? write(0, cursor, size) : read(0, cursor, size);
        CHECK(moved > 0);
        cursor += moved;
        size -= moved;
    }
}

static void receive(char *frame, size_t capacity) {
    uint8_t length[4];
    transfer(length, sizeof length, 0);
    size_t size = ((uint32_t)length[0] << 24) | ((uint32_t)length[1] << 16)
                | ((uint32_t)length[2] << 8) | length[3];
    CHECK(size > 0 && size < capacity);
    transfer(frame, size, 0);
    frame[size] = '\0';
}

static void send_frame(char *frame) {
    size_t size = strlen(frame);
    uint8_t length[] = {size >> 24, size >> 16, size >> 8, size};
    transfer(length, sizeof length, 1);
    transfer(frame, size, 1);
}

int main(int argc, char **argv) {
    CHECK(argc == 3 && strcmp(argv[1], "--rpc-fd") == 0 && strcmp(argv[2], "0") == 0);
    char frame[4096];
    receive(frame, sizeof frame);
    CHECK(strstr(frame, "\"method\":\"hello\""));
    send_frame(frame);
    receive(frame, sizeof frame);
    if (strstr(frame, "@std/notify@1.send@1")) {
        CHECK(strstr(frame, "\"message\":\"fixture\""));
        CHECK(strstr(frame, "\"recipient\":[\"principal:approver\"]"));
        send_frame("{\"method\":\"result\",\"params\":{}}");
        return 0;
    }

    if (strstr(frame, "@af/github@2.fetch_issue@2")) {
        CHECK(strstr(frame, "\"repo\":\"local/example\""));
        const char *author = "principal:approver", *editor = author;
        if (strstr(frame, "\"issue_number\":2")) {
            author = "principal:outsider";
        } else if (strstr(frame, "\"issue_number\":3")) {
            editor = "principal:outsider";
        } else {
            CHECK(strstr(frame, "\"issue_number\":1"));
        }
        int length = snprintf(frame, sizeof frame, "{\"method\":\"result\",\"params\":{"
            "\"author\":\"%s\",\"editors\":[\"%s\"],"
            "\"title\":\"Read-only connector answered\","
            "\"requirements_ref\":\"artifact:sha256:9f4673dd2a46453eaa1b52b53c2ac2b52c9e6b654488a99f2af33b124d1367d4@text/markdown:4200\"}}",
            author, editor);
        CHECK(length > 0 && (size_t)length < sizeof frame);
        send_frame(frame);
        return 0;
    }

    if (strstr(frame, "@af/git@1.seal_snapshot@1")) {
        send_frame("{\"method\":\"result\",\"params\":{"
                   "\"commit_sha\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\","
                   "\"diff_digest\":\"sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\","
                   "\"tree_ref\":\"artifact:sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc@application/vnd.af.tree:50\","
                   "\"diff_ref\":\"artifact:sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb@text/x-patch:25\","
                   "\"changed_paths\":[\"src/lib.rs\"]}}");
        return 0;
    }

    if (strstr(frame, "@std/exec@1.run@1")) {
        CHECK(strstr(frame, "\"profile\":\"task\""));
        CHECK(strstr(frame, "@application/vnd.af.tree:50"));
        send_frame("{\"method\":\"result\",\"params\":{"
                   "\"passed\":true,\"summary\":\"task check fixture\","
                   "\"checks_digest\":\"sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd\"}}");
        return 0;
    }

    CHECK(strstr(frame, "@std/agent@1.run@1"));
    CHECK(strstr(frame, "\"model\":\"fixture-model\""));
    if (strstr(frame, "\"provider\":\"evaluator\"")) {
        send_frame("{\"method\":\"result\",\"params\":{\"accepted\":true,\"reason\":\"independent fixture evaluation\"}}");
        return 0;
    }
    if (strstr(frame, "\"focus\"")) {
        if (strstr(frame, "\"focus\":\"bugs\"")) {
            send_frame("{\"method\":\"result\",\"params\":{\"blockers\":0,\"summary\":\"bugs\"}}");
        } else if (strstr(frame, "\"focus\":\"correctness\"")) {
            send_frame("{\"method\":\"result\",\"params\":{\"blockers\":0,\"summary\":\"correctness\"}}");
        } else if (strstr(frame, "\"focus\":\"optional\"")) {
            send_frame("{\"method\":\"result\",\"params\":{\"blockers\":3,\"summary\":\"optional\"}}");
        } else {
            send_frame("{\"method\":\"result\",\"params\":{\"blockers\":0,\"summary\":\"fixture review\"}}");
        }
        return 0;
    }
    CHECK(strstr(frame, "\"provider\":\"fixture\""));
    CHECK(strstr(frame, "\"include\":[\"fixture prompt\"]"));
    CHECK(!strstr(frame, "fixture-bearer"));
    char *permit = strstr(frame, "\"permits\":[\"");
    CHECK(permit);
    permit += strlen("\"permits\":[\"");
    CHECK(strspn(permit, "0123456789abcdef") == 64 && permit[64] == '"');
    char request[512];
    int length = snprintf(request, sizeof request,
        "{\"method\":\"req.inference\",\"params\":{\"permit\":\"%.64s\","
        "\"request\":{\"model\":\"fixture-model\",\"effort\":\"low\","
        "\"messages\":[{\"role\":\"user\",\"content\":\"fixture prompt\"}],"
        "\"max_output_tokens\":12}}}", permit);
    CHECK(length > 0 && (size_t)length < sizeof request);
    send_frame(request);
    receive(frame, sizeof frame);
    CHECK(strstr(frame, "\"status\":\"ok\"") && strstr(frame, "\"bytes\":[55]"));
    send_frame("{\"method\":\"result\",\"params\":{\"blockers\":7,\"summary\":\"fixture\"}}");
    return 0;
}
