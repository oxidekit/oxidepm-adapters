#include <stdio.h>
#include <string.h>

/* The named-program sandbox can start this fixture directly, without a shell
 * interpreter or a writable directory for the fake remote host. */
int main(int argc, char **argv) {
    if (argc < 4 || strcmp(argv[argc - 2], "fixture.invalid") != 0) {
        fputs("expected the fixture host\n", stderr);
        return 2;
    }
    const char *command = argv[argc - 1];
    if (strstr(command, "git rev-parse --abbrev-ref HEAD")) {
        puts("main");
    } else if (strstr(command, "git rev-parse HEAD")) {
        puts("1234567890123456789012345678901234567890");
    } else if (strstr(command, "git pull origin -- 'main'")) {
        puts("fixture checkout updated");
    } else if (strstr(command, "'oxidepm' restart 'broken'")) {
        fputs("fixture restart refused\n", stderr);
        return 1;
    } else if (strstr(command, "'oxidepm' restart 'all'")) {
        puts("fixture apps restarted");
    } else if (strstr(command, "git log --oneline --no-decorate")) {
        puts("1234567 fixture commit");
    } else if (strstr(command, "git status --short") ||
               strstr(command, "git status --porcelain")) {
        /* The fixture checkout is clean. */
    } else if (strstr(command, "git diff --stat HEAD")) {
        puts(" fixture.txt | 1 +");
    } else {
        fprintf(stderr, "unexpected fixture command: %s\n", command);
        return 2;
    }
    return 0;
}
