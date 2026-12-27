// A statically linked Linux entry. No dynamic loader, shell or process lookup may
// see the caller's environment before the command channel answers. The owner
// installs this image and its private description together in a new directory.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <signal.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

#define INPUT 3
#define INPUT_LIMIT (2U * 1024U * 1024U)
#define CLOSE_ON_EXEC (1U << 2)

static _Noreturn void refuse(void) {
    _exit(126);
}

static void require_private(int fd, mode_t mode) {
    struct stat info;
    if (fd < 0 || fstat(fd, &info) || !S_ISREG(info.st_mode) || info.st_uid != geteuid()
        || info.st_nlink != 1 || (info.st_mode & 07777) != mode)
        refuse();
}

static int installation(void) {
    char path[PATH_MAX];
    ssize_t count = readlink("/proc/self/exe", path, sizeof path);
    if (count <= 0 || (size_t)count >= sizeof path || path[0] != '/')
        refuse();
    path[count] = 0;
    char *name = strrchr(path, '/');
    if (!name || strcmp(name + 1, "prefix"))
        refuse();
    *name++ = 0;
    int dir = open(path, O_DIRECTORY | O_NOFOLLOW | O_RDONLY | O_CLOEXEC);
    struct stat actual, installed, folder;
    if (dir < 0 || fstat(dir, &folder) || folder.st_uid != geteuid()
        || (folder.st_mode & 077))
        refuse();
    int entry = openat(dir, name, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC);
    require_private(entry, 0500);
    if (stat("/proc/self/exe", &actual) || fstat(entry, &installed)
        || actual.st_dev != installed.st_dev || actual.st_ino != installed.st_ino)
        refuse();
    return dir;
}

static void transfer(int fd, const void *data, size_t length) {
    const char *bytes = data;
    while (length) {
        ssize_t written = write(fd, bytes, length);
        if (written < 0 && errno == EINTR)
            continue;
        if (written <= 0)
            refuse();
        bytes += written;
        length -= written;
    }
}

// One native count, then argv without argv[0], then envp. All entries end
// with NUL. Read access to this anonymous file requires the inherited handle.
static void preserve(int argc, char **argv, char **envp) {
    uint32_t words = argc - 1;
    size_t left = INPUT_LIMIT - sizeof words;
    int fd = memfd_create("command-input", MFD_ALLOW_SEALING);
    if (fd < INPUT || fchmod(fd, 0))
        refuse();
    transfer(fd, &words, sizeof words);
    char **groups[] = {argv + 1, envp};
    for (unsigned group = 0; group < 2; group++) {
        for (char **entry = groups[group]; *entry; entry++) {
            size_t size = strnlen(*entry, left) + 1;
            if (size > left)
                refuse();
            transfer(fd, *entry, size);
            left -= size;
        }
    }
    if (fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL)
        || lseek(fd, 0, SEEK_SET) || (fd != INPUT && dup2(fd, INPUT) != INPUT))
        refuse();
}

static char *field(char **next, char *end) {
    char *start = *next;
    char *stop = memchr(start, 0, (size_t)(end - start));
    if (!stop || stop == start)
        refuse();
    *next = stop + 1;
    return start;
}

int main(int argc, char **argv, char **envp) {
    // The kernel can attribute a write to the sender only if credentials
    // were requested in time. The wrapper requires proof on the bytes it sees.
    int enable = 1;
    (void)setsockopt(STDIN_FILENO, SOL_SOCKET, SO_PASSCRED, &enable, sizeof enable);
    if (argc != 2 || prctl(PR_SET_DUMPABLE, 0L) || getuid() != geteuid() || getgid() != getegid())
        refuse();
    preserve(argc, argv, envp);
    int dir = installation();
    int metadata = openat(dir, "start", O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC);
    require_private(metadata, 0400);
    char bytes[4 * PATH_MAX];
    ssize_t length = read(metadata, bytes, sizeof bytes);
    char extra;
    uint64_t identity[2];
    if (length < (ssize_t)sizeof identity || read(metadata, &extra, 1) != 0)
        refuse();
    memcpy(identity, bytes, sizeof identity);
    char *cursor = bytes + sizeof identity;
    char *end = bytes + length;
    const char *path = field(&cursor, end);
    if (*path != '/')
        refuse();
    int program = open(path, O_PATH | O_NOFOLLOW | O_CLOEXEC);
    struct stat image;
    if (program < 0 || fstat(program, &image) || !S_ISREG(image.st_mode)
        || image.st_dev != identity[0] || image.st_ino != identity[1])
        refuse();
    char *args[3] = {0}, *channel[3] = {0};
    args[0] = field(&cursor, end);
    args[1] = field(&cursor, end);
    for (unsigned index = 0; index < 2; index++) {
        channel[index] = field(&cursor, end);
        if (strncmp(channel[index], "SIDEKICKS_COMMAND_", sizeof "SIDEKICKS_COMMAND_" - 1))
            refuse();
    }
    if (cursor != end || syscall(SYS_close_range, INPUT + 1, ~0U, CLOSE_ON_EXEC)
        || signal(SIGPIPE, SIG_DFL) == SIG_ERR)
        refuse();
    fexecve(program, args, channel);
    refuse();
}
