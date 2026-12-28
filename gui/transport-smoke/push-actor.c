/* Native Claude-shaped fixture: handshake through Bkpr, then report OSC status
 * from the same authorized foreground process. Never invokes a real harness. */
#define _POSIX_C_SOURCE 200809L
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

static int run_capture(char *const args[], int output) {
    pid_t pid = fork();
    if (pid < 0) return 3;
    if (pid == 0) {
        if (output >= 0 && dup2(output, STDOUT_FILENO) < 0) _exit(4);
        execv(args[0], args);
        _exit(4);
    }
    int status;
    while (waitpid(pid, &status, 0) < 0) {
        if (errno != EINTR) return 5;
    }
    return WIFEXITED(status) && WEXITSTATUS(status) == 0 ? 0 : 6;
}

static int open_receipt(const char *fifo, const char *suffix) {
    char path[PATH_MAX];
    int length = snprintf(path, sizeof(path), "%s.%s", fifo, suffix);
    if (length < 0 || (size_t)length >= sizeof(path)) return -1;
    return open(path, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
}

/* The fixture writes one agent request beside the FIFO before asking for a post. */
static int post(const char *fifo, char *capture) {
    char path[PATH_MAX], request[16384];
    int length = snprintf(path, sizeof(path), "%s.post.json", fifo);
    if (length < 0 || (size_t)length >= sizeof(path)) return -1;
    FILE *input = fopen(path, "r");
    if (!input) return -1;
    size_t used = fread(request, 1, sizeof(request) - 1, input);
    int complete = feof(input) && !ferror(input);
    if (fclose(input) || !complete) return -1;
    request[used] = '\0';
    int output = open_receipt(fifo, "posted.json");
    if (output < 0) return -1;
    char *args[] = {capture, "capture", "agent", request, NULL};
    int posted = run_capture(args, output);
    return close(output) || posted ? -1 : 0;
}

static int raw_input(void) {
    struct termios mode;
    if (tcgetattr(STDIN_FILENO, &mode)) return -1;
    mode.c_iflag &= ~(IGNBRK | BRKINT | PARMRK | ISTRIP | INLCR | IGNCR | ICRNL | IXON);
    mode.c_oflag &= ~OPOST;
    mode.c_lflag &= ~(ECHO | ECHONL | ICANON | ISIG | IEXTEN);
    mode.c_cflag = (mode.c_cflag & ~(CSIZE | PARENB)) | CS8;
    mode.c_cc[VMIN] = 1;
    mode.c_cc[VTIME] = 0;
    return tcsetattr(STDIN_FILENO, TCSANOW, &mode);
}

static long long milliseconds(void) {
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now)) return -1;
    return (long long)now.tv_sec * 1000 + now.tv_nsec / 1000000;
}

static int query_clipboard(const char *fifo) {
    if (raw_input()) return -1;
    fputs("\033]52;c;?\007", stdout);
    if (fflush(stdout)) return -1;
    unsigned char bytes[4096];
    size_t used = 0;
    long long started = milliseconds();
    if (started < 0) return -1;
    while (used < sizeof(bytes)) {
        long long now = milliseconds();
        if (now < 0) return -1;
        int remaining = (int)(started + 10000 - now);
        if (remaining <= 0) break;
        struct pollfd input = { .fd = STDIN_FILENO, .events = POLLIN };
        int ready = poll(&input, 1, remaining);
        if (ready < 0 && errno == EINTR) continue;
        if (ready <= 0) break;
        ssize_t count = read(STDIN_FILENO, bytes + used, sizeof(bytes) - used);
        if (count < 0 && errno == EINTR) continue;
        if (count <= 0) break;
        used += (size_t)count;
        if (memchr(bytes, '\007', used) || (used >= 2 && bytes[used - 2] == '\033' && bytes[used - 1] == '\\')) break;
    }
    int output = open_receipt(fifo, "clipboard.bin");
    if (output < 0) return -1;
    for (size_t offset = 0; offset < used;) {
        ssize_t written = write(output, bytes + offset, used - offset);
        if (written < 0 && errno == EINTR) continue;
        if (written <= 0) { close(output); return -1; }
        offset += (size_t)written;
    }
    return close(output);
}

int main(int argc, char **argv) {
    int scripted = argc >= 3 && !strcmp(argv[argc - 2], "--");
    char *capture = getenv("BKPR_CAPTURE_PROGRAM");
    if (!capture) return 2;
    char *bind[] = {capture, "capture", "bind", "--source", "claude_hook",
                    "--session-id", scripted ? "PUSH_SYNTHETIC_0" : "MOBILE_SYNTHETIC_1", NULL};
    int bound = run_capture(bind, -1);
    if (bound) return bound;
    if (!scripted) {
        puts("Remote agent ready");
        fflush(stdout);
        for (;;) pause();
    }

    int fd = open(argv[argc - 1], O_RDWR | O_CLOEXEC);
    if (fd < 0) return 7;
    FILE *source = fdopen(fd, "r");
    if (!source) return 8;
    for (char line[32]; fgets(line, sizeof(line), source); ) {
        if (!strcmp(line, "attention\n")) {
            fputs("\033]7501;state=blocked:kind=question:app=claude:message=PRIVATE_PROMPT_MUST_NEVER_PUSH\007"
                  "\033]2;processed-attention\007", stdout);
        } else if (!strcmp(line, "working\n")) {
            fputs("\033]7501;state=working:app=claude\007\033]2;processed-working\007", stdout);
        } else if (!strcmp(line, "post\n")) {
            if (post(argv[argc - 1], capture)) return 12;
            fputs("\033]2;processed-post\007", stdout);
        } else if (!strcmp(line, "coordinator\n") || !strcmp(line, "coordinator-status\n")) {
            int inspect = !strcmp(line, "coordinator-status\n");
            int output = open_receipt(argv[argc - 1], "role.json");
            if (output < 0) return 13;
            char *request[] = {capture, "capture", "agent", inspect
                ? "{\"method\":\"role_status\",\"role\":\"coordinator\"}"
                : "{\"method\":\"role_request\",\"role\":\"coordinator\"}", NULL};
            int requested = run_capture(request, output);
            if (close(output) || requested) return 14;
            fputs(inspect ? "\033]2;processed-coordinator-status\007"
                          : "\033]2;processed-coordinator\007", stdout);
        } else if (!strcmp(line, "clip-ready\n")) {
            if (raw_input()) return 15;
            fputs("Clipboard fixture ready\r\n\033]2;processed-clip-ready\007", stdout);
        } else if (!strcmp(line, "clip-write\n")) {
            fputs("\033]52;c;Zmlyc3QgcGFyYWdyYXBoCgrPgCDwn5CdIGXMgQBsYXN0IGxpbmUK\007"
                  "Clipboard write completed\r\n\033]2;processed-clip-write\007", stdout);
        } else if (!strcmp(line, "clip-query\n")) {
            if (query_clipboard(argv[argc - 1])) return 16;
            fputs("Clipboard query completed\r\n\033]2;processed-clip-query\007", stdout);
        } else if (!strcmp(line, "resume-echo\n")) {
            struct pollfd input = { .fd = STDIN_FILENO, .events = POLLIN };
            char key;
            if (poll(&input, 1, 15000) <= 0 || read(STDIN_FILENO, &key, 1) != 1 || key != 'x') return 17;
            fputs("Pane echoed x\r\n\033]2;processed-resume-echo\007", stdout);
        } else {
            return 9;
        }
        if (fflush(stdout)) return 10;
    }
    return fclose(source) == 0 ? 0 : 11;
}
