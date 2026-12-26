/* A program `simctl spawn` leaves behind: silent, ignores SIGTERM and SIGHUP, ends by itself after 120 s. */
#include <signal.h>
#include <unistd.h>
int main(void) {
    signal(SIGTERM, SIG_IGN);
    signal(SIGHUP, SIG_IGN);
    alarm(120);
    for (;;) pause();
}
