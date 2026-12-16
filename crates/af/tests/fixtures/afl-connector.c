#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <sys/wait.h>
#if defined(FIXTURE_POOL_FENCE) || defined(FIXTURE_PRE_HELLO)
#include <signal.h>
#include <sys/prctl.h>
#endif
#include <unistd.h>

#ifdef FIXTURE_EARLY_CALLBACK
#include <signal.h>
#include <sys/prctl.h>
#endif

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
#ifdef FIXTURE_PRE_HELLO
    sigset_t signals;
    CHECK(sigemptyset(&signals) == 0);
    CHECK(sigaddset(&signals, SIGUSR1) == 0);
    CHECK(sigprocmask(SIG_BLOCK, &signals, NULL) == 0);
    int hold[2];
    CHECK(pipe(hold) == 0);
    pid_t child = fork();
    CHECK(child >= 0);
    if (!child) {
        CHECK(close(hold[1]) == 0);
        char data;
        CHECK(read(hold[0], &data, 1) == 0);
        return 0;
    }
    CHECK(close(hold[0]) == 0);
    CHECK(prctl(PR_SET_NAME, "af-pre-hello", 0, 0, 0) == 0);
    int decision;
    CHECK(sigwait(&signals, &decision) == 0);
    CHECK(close(hold[1]) == 0);
    CHECK(waitpid(child, NULL, 0) == child);
#endif
    char frame[4096];
    receive(frame, sizeof frame);
    CHECK(strstr(frame, "\"method\":\"hello\""));
    send_frame(frame);
    receive(frame, sizeof frame);
#ifdef FIXTURE_PR_RESULT
    CHECK(strstr(frame, "\"method\":\"call\""));
    CHECK(strstr(frame, "\"operation\":\"@af/git@1.fetch_pr@1\""));
    CHECK(strstr(frame, "\"repo\":\"local/example\""));
    const char *number = strstr(frame, FIXTURE_PR_NUMBER);
    CHECK(number);
    char after_number = number[strlen(FIXTURE_PR_NUMBER)];
    CHECK(after_number == ',' || after_number == '}');
    CHECK(strstr(frame, FIXTURE_PR_HEAD));
    send_frame(FIXTURE_PR_RESULT);
    return 0;
#else
#ifdef FIXTURE_POOL_FENCE
    {
    char *identity = strstr(frame, "\"identity\":{");
    CHECK(identity);
    identity += strlen("\"identity\":");
    char *identity_end = strchr(identity, '}');
    CHECK(identity_end);
    int identity_length = (int)(identity_end - identity + 1);
    CHECK(strstr(frame, "@af/github@2.fetch_issue@2"));
    const char *title = "replacement";
    const char *usage = "null";
    if (strstr(identity, "\"crash-fence\"") && strstr(frame, "afl/connector-reconcile@1")) {
        sigset_t signals;
        CHECK(sigemptyset(&signals) == 0);
        CHECK(sigaddset(&signals, SIGUSR1) == 0);
        CHECK(sigaddset(&signals, SIGUSR2) == 0);
        CHECK(sigaddset(&signals, SIGHUP) == 0);
        CHECK(sigprocmask(SIG_BLOCK, &signals, NULL) == 0);
        CHECK(prctl(PR_SET_NAME, "af-fixture-get", 0, 0, 0) == 0);
        int decision;
        CHECK(sigwait(&signals, &decision) == 0);
        if (decision == SIGHUP) {
            return 1;
        }
        if (decision == SIGUSR2) {
            strstr(identity, "crash-fence")[0] = 'X';
        }
        title = "original completion";
        usage = "{\"tokens\":12,\"cost_microusd\":17}";
    } else if (strstr(identity, "\"crash-fence\"") || strstr(identity, "\"cancel-fence\"")) {
        CHECK(strstr(frame, "afl/connector-dispatch@1"));
        int hold[2];
        CHECK(pipe(hold) == 0);
        pid_t child = fork();
        CHECK(child >= 0);
        if (!child) {
            CHECK(close(hold[1]) == 0);
            char data;
            CHECK(read(hold[0], &data, 1) == 0);
            return 0;
        }
        CHECK(prctl(PR_SET_NAME, "af-fixture-done", 0, 0, 0) == 0);
        CHECK(waitpid(child, NULL, 0) == child);
        return 0;
    } else {
        CHECK(strstr(frame, "afl/connector-dispatch@1"));
    }
    char result[4096];
    int length = snprintf(result, sizeof result,
        "{\"method\":\"afl/connector-completed@1\",\"params\":{\"identity\":%.*s,"
        "\"result\":{\"author\":\"principal:approver\",\"editors\":[\"principal:approver\"],"
        "\"title\":\"%s\",\"requirements_ref\":\"fixture\"},\"usage\":%s}}",
        identity_length, identity, title, usage);
    CHECK(length > 0 && (size_t)length < sizeof result);
    send_frame(result);
    return 0;
    }
#endif
    if (strstr(frame, "@std/notify@1.send@1")) {
#ifdef FIXTURE_MONITOR_CLOCK
        CHECK(strstr(frame, "\"message\":\"monitor snapshot "));
#else
        CHECK(strstr(frame, "\"message\":\"fixture\""));
#endif
        CHECK(strstr(frame, "\"recipient\":[\"principal:approver\"]"));
        send_frame("{\"method\":\"result\",\"params\":{}}");
        return 0;
    }

    if (strstr(frame, "\"method\":\"suspend/initiate\"")) {
        CHECK(strstr(frame, "@af/github@2.fetch_issue@2"));
        CHECK(strstr(frame, "\"host_wait_token\":\"wt1-"));
        CHECK(strstr(frame, "\"idempotency_key\":"));
        CHECK(strstr(frame, "\"deadline_anchor_utc_hi_ms\":"));
        if (strstr(frame, "\"issue_number\":5")) {
#ifdef FIXTURE_EARLY_CALLBACK
            // Let the test observe this worker stopped before it releases the pending reply.
            CHECK(prctl(PR_SET_NAME, FIXTURE_EARLY_CALLBACK, 0L, 0L, 0L) == 0);
            CHECK(raise(SIGSTOP) == 0);
#else
            // Drop the initiation reply. The gateway can still settle the recorded token.
            _exit(55);
#endif
        }
        if (!strstr(frame, "\"issue_number\":1")) {
            send_frame("{\"method\":\"suspend/pending\"}");
            return 0;
        }
    }

    if (strstr(frame, "@af/github@2.fetch_issue@2")) {
        CHECK(strstr(frame, "\"repo\":\"local/example\""));
#ifdef FIXTURE_AMBIGUOUS_ISSUE
        CHECK(strstr(frame, "\"method\":\"call\""));
        CHECK(strstr(frame, "\"operation\":\"@af/github@2.fetch_issue@2\""));
        const char *number = strstr(frame, "\"issue_number\":1");
        CHECK(number);
        char after_number = number[strlen("\"issue_number\":1")];
        CHECK(after_number == ',' || after_number == '}');
        /* Acknowledge the exact call using the protocol, with no result frame. */
        send_frame("{\"method\":\"error\",\"params\":\"Delegated issue read received without a result\"}");
        return 0;
#else
        const char *author = "principal:approver", *editor = author;
        if (strstr(frame, "\"issue_number\":2")) {
            author = "principal:outsider";
        } else if (strstr(frame, "\"issue_number\":3")) {
            editor = "principal:outsider";
        } else {
            CHECK(strstr(frame, "\"issue_number\":1"));
        }
#ifdef FIXTURE_MONITOR_ERROR
        send_frame("{\"method\":\"watch.result@1\",\"params\":{"
            "\"outcome\":{\"status\":\"read_failed\"},"
            "\"usage\":{\"cost_microusd\":" FIXTURE_MONITOR_ERROR_COST
            ",\"tokens\":" FIXTURE_MONITOR_ERROR_TOKENS "}}}");
        return 0;
#endif
        const char *title = "Read-only connector answered";
#ifdef FIXTURE_MONITOR_CLOCK
        struct timespec now;
        CHECK(clock_gettime(CLOCK_REALTIME, &now) == 0);
        char clock_title[64];
        int title_length = snprintf(clock_title, sizeof clock_title, "monitor snapshot %lld.%09ld",
            (long long)now.tv_sec, now.tv_nsec);
        CHECK(title_length > 0 && (size_t)title_length < sizeof clock_title);
        title = clock_title;
#endif
#ifdef FIXTURE_MONITOR_RECEIPT
        const char *prefix = "{\"method\":\"watch.result@1\",\"params\":{"
            "\"usage\":{\"cost_microusd\":2,\"tokens\":1},"
            "\"outcome\":{\"status\":\"completed\",\"value\":";
        const char *suffix = "}}}";
#else
        const char *prefix = "{\"method\":\"result\",\"params\":";
        const char *suffix = "}";
#endif
        int length = snprintf(frame, sizeof frame, "%s{"
            "\"author\":\"%s\",\"editors\":[\"%s\"],"
            "\"title\":\"%s\","
            "\"requirements_ref\":\"artifact:sha256:9f4673dd2a46453eaa1b52b53c2ac2b52c9e6b654488a99f2af33b124d1367d4@text/markdown:4200\"}%s",
            prefix, author, editor, title, suffix);
        CHECK(length > 0 && (size_t)length < sizeof frame);
        send_frame(frame);
        return 0;
#endif
    }

    CHECK(strstr(frame, "@std/agent@1.run@1"));
    CHECK(strstr(frame, "\"model\":\"fixture-model\""));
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
#endif
}
