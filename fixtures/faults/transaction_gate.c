// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <limits.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

static int selected(const char *boundary) {
    const char *mode = getenv("SKILL_FIXTURE_STOP_BOUNDARY");
    const char *arm = getenv("SKILL_FIXTURE_STOP_ARM");
    return mode && arm && strcmp(mode, boundary) == 0 && access(arm, F_OK) == 0;
}

static void stop_fixture(void) {
    const char *hit = getenv("SKILL_FIXTURE_STOP_HIT");
    if (!hit) {
        return;
    }
    int marker = open(hit, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0600);
    if (marker < 0) {
        return;
    }
    close(marker);
    raise(SIGSTOP);
}

static int is_fixture_wal(int fd) {
    const char *wal = getenv("SKILL_FIXTURE_STOP_WAL");
    char descriptor[64];
    char path[PATH_MAX + 1];
    snprintf(descriptor, sizeof(descriptor), "/proc/self/fd/%d", fd);
    ssize_t length = readlink(descriptor, path, sizeof(path) - 1);
    if (!wal || length < 0) {
        return 0;
    }
    path[length] = '\0';
    return strcmp(path, wal) == 0;
}

ssize_t pwrite64(int fd, const void *buffer, size_t count, off64_t offset) {
    ssize_t (*next)(int, const void *, size_t, off64_t) = dlsym(RTLD_NEXT, "pwrite64");
    if (selected("before-commit") && is_fixture_wal(fd)) {
        stop_fixture();
    }
    return next(fd, buffer, count, offset);
}

ssize_t send(int fd, const void *buffer, size_t count, int flags) {
    ssize_t (*next)(int, const void *, size_t, int) = dlsym(RTLD_NEXT, "send");
    if (selected("after-commit")) {
        stop_fixture();
    }
    return next(fd, buffer, count, flags);
}
