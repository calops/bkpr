/* Native Claude-shaped fixture: handshake through Bkpr, then report OSC status
 * from the same authorized foreground process. Never invokes a real harness. */
#define _POSIX_C_SOURCE 200809L
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (argc < 3 || strcmp(argv[argc - 2], "--")) return 1;
    const char *capture = getenv("BKPR_CAPTURE_PROGRAM");
    if (!capture) return 2;
    pid_t pid = fork();
    if (pid < 0) return 3;
    if (pid == 0) {
        execl(capture, capture, "capture", "bind", "--source", "claude_hook",
              "--session-id", "PUSH_SYNTHETIC_0", (char *)NULL);
        _exit(4);
    }
    int status;
    while (waitpid(pid, &status, 0) < 0) {
        if (errno != EINTR) return 5;
    }
    if (!WIFEXITED(status) || WEXITSTATUS(status)) return 6;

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
        } else {
            return 9;
        }
        if (fflush(stdout)) return 10;
    }
    return fclose(source) == 0 ? 0 : 11;
}
