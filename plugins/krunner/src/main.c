#define _GNU_SOURCE

#include <systemd/sd-bus.h>

#include <ctype.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <signal.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/time.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

#define SERVICE_NAME "org.cari.KRunner"
#define OBJECT_PATH "/runner"
#define INTERFACE_NAME "org.kde.krunner1"
#define DEFAULT_SOCKET_PATH "/run/cari/search.sock"
#define MAX_MATCHES 25U
#define MAX_RESPONSE_BYTES (1024U * 1024U)
#define MAX_PATH_BYTES (64U * 1024U)
#define MAX_QUERY_BYTES 4096U
#define SOCKET_TIMEOUT_MS 150

typedef struct {
    char **items;
    size_t count;
} PathList;

typedef struct {
    sd_bus *bus;
    char socket_path[sizeof(((struct sockaddr_un *)0)->sun_path)];
} Runner;

static volatile sig_atomic_t stopping;

static bool expected_bus_disconnect(int result)
{
    return result == -ECONNRESET || result == -ENOTCONN || result == -EPIPE;
}

static void handle_signal(int signal_number)
{
    (void)signal_number;
    stopping = 1;
}

static int install_signal_handlers(void)
{
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_handler = handle_signal;
    sigemptyset(&action.sa_mask);
    if (sigaction(SIGINT, &action, NULL) < 0)
        return -errno;
    if (sigaction(SIGTERM, &action, NULL) < 0)
        return -errno;

    struct sigaction ignore_pipe;
    memset(&ignore_pipe, 0, sizeof(ignore_pipe));
    ignore_pipe.sa_handler = SIG_IGN;
    sigemptyset(&ignore_pipe.sa_mask);
    if (sigaction(SIGPIPE, &ignore_pipe, NULL) < 0)
        return -errno;
    return 0;
}

static size_t utf8_character_count(const char *text)
{
    size_t count = 0;
    const unsigned char *cursor = (const unsigned char *)text;
    while (*cursor != '\0') {
        if ((*cursor & 0xc0U) != 0x80U)
            count++;
        cursor++;
    }
    return count;
}

static bool valid_utf8(const unsigned char *text, size_t length)
{
    size_t index = 0;
    while (index < length) {
        const unsigned char first = text[index];
        size_t continuation_count = 0;

        if (first <= 0x7fU) {
            index++;
            continue;
        }
        if (first >= 0xc2U && first <= 0xdfU)
            continuation_count = 1;
        else if (first >= 0xe0U && first <= 0xefU)
            continuation_count = 2;
        else if (first >= 0xf0U && first <= 0xf4U)
            continuation_count = 3;
        else
            return false;

        if (continuation_count > length - index - 1)
            return false;
        for (size_t offset = 1; offset <= continuation_count; offset++) {
            if ((text[index + offset] & 0xc0U) != 0x80U)
                return false;
        }
        if ((first == 0xe0U && text[index + 1] < 0xa0U)
            || (first == 0xedU && text[index + 1] >= 0xa0U)
            || (first == 0xf0U && text[index + 1] < 0x90U)
            || (first == 0xf4U && text[index + 1] >= 0x90U))
            return false;
        index += continuation_count + 1;
    }
    return true;
}

static void path_list_clear(PathList *paths)
{
    if (paths == NULL)
        return;
    for (size_t index = 0; index < paths->count; index++)
        free(paths->items[index]);
    free(paths->items);
    paths->items = NULL;
    paths->count = 0;
}

static int set_socket_timeouts(int fd)
{
    const struct timeval timeout = {
        .tv_sec = SOCKET_TIMEOUT_MS / 1000,
        .tv_usec = (SOCKET_TIMEOUT_MS % 1000) * 1000,
    };
    if (setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)) < 0)
        return -errno;
    if (setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof(timeout)) < 0)
        return -errno;
    return 0;
}

static int connect_socket(const char *socket_path)
{
    if (socket_path == NULL || socket_path[0] == '\0'
        || strlen(socket_path) >= sizeof(((struct sockaddr_un *)0)->sun_path)) {
        errno = ENAMETOOLONG;
        return -1;
    }

    const int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0)
        return -1;

    const int original_flags = fcntl(fd, F_GETFL, 0);
    if (original_flags < 0 || fcntl(fd, F_SETFL, original_flags | O_NONBLOCK) < 0) {
        const int error = errno;
        close(fd);
        errno = error;
        return -1;
    }

    struct sockaddr_un address;
    memset(&address, 0, sizeof(address));
    address.sun_family = AF_UNIX;
    memcpy(address.sun_path, socket_path, strlen(socket_path) + 1);
    const socklen_t address_length =
        (socklen_t)(offsetof(struct sockaddr_un, sun_path) + strlen(socket_path) + 1);

    int result = connect(fd, (const struct sockaddr *)&address, address_length);
    if (result < 0 && errno == EINPROGRESS) {
        struct pollfd poll_descriptor = {.fd = fd, .events = POLLOUT, .revents = 0};
        result = poll(&poll_descriptor, 1, SOCKET_TIMEOUT_MS);
        if (result == 0) {
            close(fd);
            errno = ETIMEDOUT;
            return -1;
        }
        if (result < 0) {
            const int error = errno;
            close(fd);
            errno = error;
            return -1;
        }
        int socket_error = 0;
        socklen_t socket_error_length = sizeof(socket_error);
        if (getsockopt(fd, SOL_SOCKET, SO_ERROR, &socket_error, &socket_error_length) < 0) {
            const int error = errno;
            close(fd);
            errno = error;
            return -1;
        }
        if (socket_error != 0) {
            close(fd);
            errno = socket_error;
            return -1;
        }
    } else if (result < 0) {
        const int error = errno;
        close(fd);
        errno = error;
        return -1;
    }

    if (fcntl(fd, F_SETFL, original_flags) < 0 || set_socket_timeouts(fd) < 0) {
        const int error = errno;
        close(fd);
        errno = error;
        return -1;
    }
    return fd;
}

static int send_all(int fd, const char *buffer, size_t length)
{
    size_t sent = 0;
    while (sent < length) {
        const ssize_t result = send(fd, buffer + sent, length - sent, MSG_NOSIGNAL);
        if (result < 0) {
            if (errno == EINTR)
                continue;
            return -errno;
        }
        if (result == 0)
            return -EPIPE;
        sent += (size_t)result;
    }
    return 0;
}

static int path_list_append(PathList *paths, const char *line, size_t length)
{
    if (length == 0)
        return 0;
    if (length > MAX_PATH_BYTES || memchr(line, '\0', length) != NULL
        || !valid_utf8((const unsigned char *)line, length))
        return -EBADMSG;

    char *copy = malloc(length + 1);
    if (copy == NULL)
        return -ENOMEM;
    memcpy(copy, line, length);
    copy[length] = '\0';
    paths->items[paths->count++] = copy;
    return 0;
}

static int parse_response(char *buffer, size_t length, PathList *paths)
{
    paths->items = calloc(MAX_MATCHES, sizeof(*paths->items));
    if (paths->items == NULL)
        return -ENOMEM;

    size_t start = 0;
    for (size_t index = 0; index <= length && paths->count < MAX_MATCHES; index++) {
        if (index != length && buffer[index] != '\n')
            continue;
        size_t line_length = index - start;
        if (line_length > 0 && buffer[start + line_length - 1] == '\r')
            line_length--;
        const int result = path_list_append(paths, buffer + start, line_length);
        if (result < 0)
            return result;
        start = index + 1;
    }
    return 0;
}

static int query_socket(const char *socket_path, const char *query, PathList *paths)
{
    memset(paths, 0, sizeof(*paths));
    const size_t query_length = strlen(query);
    if (query_length > MAX_QUERY_BYTES - 4
        || strpbrk(query, "\r\n") != NULL)
        return -EINVAL;

    const size_t request_capacity = query_length + 16;
    char *request = malloc(request_capacity);
    if (request == NULL)
        return -ENOMEM;
    const int request_length =
        snprintf(request, request_capacity, "%u\t%s\n", MAX_MATCHES, query);
    if (request_length < 0 || (size_t)request_length >= request_capacity) {
        free(request);
        return -EOVERFLOW;
    }

    const int fd = connect_socket(socket_path);
    if (fd < 0) {
        free(request);
        return -errno;
    }
    int result = send_all(fd, request, (size_t)request_length);
    free(request);
    if (result < 0) {
        close(fd);
        return result;
    }
    if (shutdown(fd, SHUT_WR) < 0) {
        result = -errno;
        close(fd);
        return result;
    }

    size_t capacity = 4096;
    size_t used = 0;
    char *response = malloc(capacity + 1);
    if (response == NULL) {
        close(fd);
        return -ENOMEM;
    }
    for (;;) {
        if (used == capacity) {
            if (capacity >= MAX_RESPONSE_BYTES) {
                result = -EOVERFLOW;
                break;
            }
            size_t new_capacity = capacity * 2;
            if (new_capacity > MAX_RESPONSE_BYTES)
                new_capacity = MAX_RESPONSE_BYTES;
            char *grown = realloc(response, new_capacity + 1);
            if (grown == NULL) {
                result = -ENOMEM;
                break;
            }
            response = grown;
            capacity = new_capacity;
        }

        const ssize_t received = recv(fd, response + used, capacity - used, 0);
        if (received == 0) {
            response[used] = '\0';
            result = parse_response(response, used, paths);
            break;
        }
        if (received < 0) {
            if (errno == EINTR)
                continue;
            result = -errno;
            break;
        }
        used += (size_t)received;
        if (used > MAX_RESPONSE_BYTES) {
            result = -EOVERFLOW;
            break;
        }
    }
    free(response);
    close(fd);
    if (result < 0)
        path_list_clear(paths);
    return result;
}

static int ascii_case_equal(const char *left, const char *right)
{
    while (*left != '\0' && *right != '\0') {
        if (tolower((unsigned char)*left) != tolower((unsigned char)*right))
            return 0;
        left++;
        right++;
    }
    return *left == '\0' && *right == '\0';
}

static int ascii_case_prefix(const char *text, const char *prefix)
{
    while (*prefix != '\0') {
        if (*text == '\0' || tolower((unsigned char)*text) != tolower((unsigned char)*prefix))
            return 0;
        text++;
        prefix++;
    }
    return 1;
}

static int ascii_case_contains(const char *text, const char *query)
{
    if (*query == '\0')
        return 1;
    const size_t query_length = strlen(query);
    const size_t text_length = strlen(text);
    if (query_length > text_length)
        return 0;
    for (size_t offset = 0; offset <= text_length - query_length; offset++) {
        size_t index = 0;
        while (index < query_length
               && tolower((unsigned char)text[offset + index])
                      == tolower((unsigned char)query[index])
        ) {
            index++;
        }
        if (index == query_length)
            return 1;
    }
    return 0;
}

static char *path_basename_copy(const char *path)
{
    size_t length = strlen(path);
    while (length > 1 && path[length - 1] == '/')
        length--;
    if (length == 1 && path[0] == '/')
        return strdup("/");
    size_t start = length;
    while (start > 0 && path[start - 1] != '/')
        start--;
    const size_t basename_length = length - start;
    char *basename = malloc(basename_length + 1);
    if (basename == NULL)
        return NULL;
    memcpy(basename, path + start, basename_length);
    basename[basename_length] = '\0';
    return basename;
}

static int append_property_string(sd_bus_message *reply, const char *key, const char *value)
{
    int result = sd_bus_message_open_container(reply, SD_BUS_TYPE_ARRAY, "{sv}");
    if (result < 0)
        return result;
    int depth = 1;

    result = sd_bus_message_open_container(reply, SD_BUS_TYPE_DICT_ENTRY, "sv");
    if (result < 0)
        goto fail;
    depth++;
    result = sd_bus_message_append(reply, "s", key);
    if (result < 0)
        goto fail;
    result = sd_bus_message_open_container(reply, SD_BUS_TYPE_VARIANT, "s");
    if (result < 0)
        goto fail;
    depth++;
    result = sd_bus_message_append(reply, "s", value);
    if (result < 0)
        goto fail;
    result = sd_bus_message_close_container(reply);
    if (result < 0)
        goto fail;
    depth--;
    result = sd_bus_message_close_container(reply);
    if (result < 0)
        goto fail;
    depth--;
    result = sd_bus_message_close_container(reply);
    if (result < 0)
        goto fail;
    return 0;

fail:
    while (depth-- > 0)
        (void)sd_bus_message_close_container(reply);
    return result;
}

static int append_match(
    sd_bus_message *reply,
    const char *id,
    const char *text,
    const char *icon,
    int type,
    double relevance,
    const char *subtext
)
{
    int result = sd_bus_message_open_container(reply, SD_BUS_TYPE_STRUCT, "sssida{sv}");
    if (result < 0)
        return result;
    bool struct_open = true;
    result = sd_bus_message_append(reply, "sssid", id, text, icon, type, relevance);
    if (result < 0)
        goto fail;
    result = append_property_string(reply, "subtext", subtext);
    if (result < 0)
        goto fail;
    result = sd_bus_message_close_container(reply);
    if (result < 0)
        goto fail;
    struct_open = false;
    return 0;

fail:
    if (struct_open)
        (void)sd_bus_message_close_container(reply);
    return result;
}

static int append_action(sd_bus_message *reply, const char *id, const char *text, const char *icon)
{
    int result = sd_bus_message_open_container(reply, SD_BUS_TYPE_STRUCT, "sss");
    if (result < 0)
        return result;
    result = sd_bus_message_append(reply, "sss", id, text, icon);
    const int close_result = sd_bus_message_close_container(reply);
    return result < 0 ? result : close_result;
}

static int send_reply(sd_bus *bus, sd_bus_message *reply)
{
    const int result = sd_bus_send(bus, reply, NULL);
    sd_bus_message_unref(reply);
    return result < 0 ? result : 1;
}

static int method_match(sd_bus_message *message, void *userdata, sd_bus_error *ret_error)
{
    (void)ret_error;
    Runner *runner = userdata;
    const char *query = NULL;
    int result = sd_bus_message_read(message, "s", &query);
    if (result <= 0)
        return result < 0 ? result : -EINVAL;

    sd_bus_message *reply = NULL;
    result = sd_bus_message_new_method_return(message, &reply);
    if (result < 0)
        return result;
    result = sd_bus_message_open_container(reply, SD_BUS_TYPE_ARRAY, "(sssida{sv})");
    if (result < 0) {
        sd_bus_message_unref(reply);
        return result;
    }

    if (utf8_character_count(query) >= 2) {
        PathList paths = {0};
        result = query_socket(runner->socket_path, query, &paths);
        if (result < 0) {
            char subtext[sizeof(runner->socket_path) + 64];
            const int formatted = snprintf(
                subtext,
                sizeof(subtext),
                "Start cari watch to enable live Btrfs search (%s)",
                runner->socket_path
            );
            if (formatted < 0 || (size_t)formatted >= sizeof(subtext))
                result = -EOVERFLOW;
            else
                result = append_match(
                    reply,
                    "cari-service-offline",
                    "cari service is not running",
                    "dialog-warning",
                    50,
                    0.1,
                    subtext
                );
        } else {
            for (size_t index = 0; index < paths.count; index++) {
                char *basename = path_basename_copy(paths.items[index]);
                if (basename == NULL) {
                    result = -ENOMEM;
                    break;
                }
                struct stat metadata;
                const char *icon = "text-x-generic";
                if (stat(paths.items[index], &metadata) == 0 && S_ISDIR(metadata.st_mode))
                    icon = "folder";

                int match_type = 70;
                double relevance = 0.65;
                if (ascii_case_equal(basename, query)) {
                    match_type = 100;
                    relevance = 1.0;
                } else if (ascii_case_prefix(basename, query)) {
                    match_type = 80;
                    relevance = 0.9;
                } else if (ascii_case_contains(basename, query)) {
                    match_type = 80;
                    relevance = 0.8;
                }

                result = append_match(
                    reply,
                    paths.items[index],
                    basename,
                    icon,
                    match_type,
                    relevance,
                    paths.items[index]
                );
                free(basename);
                if (result < 0)
                    break;
            }
        }
        path_list_clear(&paths);
    }

    if (result < 0) {
        (void)sd_bus_message_close_container(reply);
        sd_bus_message_unref(reply);
        return result;
    }
    result = sd_bus_message_close_container(reply);
    if (result < 0) {
        sd_bus_message_unref(reply);
        return result;
    }
    return send_reply(runner->bus, reply);
}

static int method_actions(sd_bus_message *message, void *userdata, sd_bus_error *ret_error)
{
    (void)ret_error;
    Runner *runner = userdata;
    sd_bus_message *reply = NULL;
    int result = sd_bus_message_new_method_return(message, &reply);
    if (result < 0)
        return result;
    result = sd_bus_message_open_container(reply, SD_BUS_TYPE_ARRAY, "(sss)");
    if (result < 0) {
        sd_bus_message_unref(reply);
        return result;
    }
    result = append_action(reply, "open-folder", "Open Containing Folder", "folder-open");
    if (result >= 0)
        result = append_action(reply, "copy-path", "Copy Full Path", "edit-copy");
    if (result < 0) {
        (void)sd_bus_message_close_container(reply);
        sd_bus_message_unref(reply);
        return result;
    }
    result = sd_bus_message_close_container(reply);
    if (result < 0) {
        sd_bus_message_unref(reply);
        return result;
    }
    return send_reply(runner->bus, reply);
}

static void redirect_child_output(void)
{
    const int null_fd = open("/dev/null", O_RDWR | O_CLOEXEC);
    if (null_fd < 0)
        return;
    (void)dup2(null_fd, STDOUT_FILENO);
    (void)dup2(null_fd, STDERR_FILENO);
    if (null_fd > STDERR_FILENO)
        close(null_fd);
}

static void close_bus_descriptor(const Runner *runner)
{
    const int bus_fd = sd_bus_get_fd(runner->bus);
    if (bus_fd >= 0)
        close(bus_fd);
}

static int spawn_detached(const Runner *runner, char *const argv[], int input_fd)
{
    const pid_t first_child = fork();
    if (first_child < 0)
        return -errno;
    if (first_child == 0) {
        if (setsid() < 0)
            _exit(127);
        const pid_t detached_child = fork();
        if (detached_child < 0)
            _exit(127);
        if (detached_child > 0)
            _exit(0);

        if (input_fd >= 0) {
            if (dup2(input_fd, STDIN_FILENO) < 0)
                _exit(127);
            if (input_fd != STDIN_FILENO)
                close(input_fd);
        } else {
            const int null_fd = open("/dev/null", O_RDONLY | O_CLOEXEC);
            if (null_fd >= 0) {
                (void)dup2(null_fd, STDIN_FILENO);
                if (null_fd != STDIN_FILENO)
                    close(null_fd);
            }
        }
        close_bus_descriptor(runner);
        redirect_child_output();
        execvp(argv[0], argv);
        _exit(127);
    }

    int status = 0;
    while (waitpid(first_child, &status, 0) < 0) {
        if (errno == EINTR)
            continue;
        return -errno;
    }
    return 0;
}

static char *parent_directory(const char *path)
{
    size_t length = strlen(path);
    while (length > 1 && path[length - 1] == '/')
        length--;
    if (length == 1 && path[0] == '/')
        return strdup("/");

    size_t slash = length;
    while (slash > 0 && path[slash - 1] != '/')
        slash--;
    if (slash == 0)
        return strdup(".");
    if (slash == 1)
        return strdup("/");
    while (slash > 1 && path[slash - 1] == '/')
        slash--;
    char *parent = malloc(slash);
    if (parent == NULL)
        return NULL;
    memcpy(parent, path, slash - 1);
    parent[slash - 1] = '\0';
    return parent;
}

static int copy_path_to_clipboard(const Runner *runner, const char *path)
{
    int pipe_fds[2];
    if (pipe2(pipe_fds, O_CLOEXEC) < 0)
        return -errno;

    char *wl_copy_argv[] = {(char *)"wl-copy", NULL};
    char *xclip_argv[] = {(char *)"xclip", (char *)"-selection", (char *)"clipboard", NULL};
    const pid_t first_child = fork();
    if (first_child < 0) {
        const int error = errno;
        close(pipe_fds[0]);
        close(pipe_fds[1]);
        return -error;
    }
    if (first_child == 0) {
        close(pipe_fds[1]);
        if (setsid() < 0)
            _exit(127);
        const pid_t detached_child = fork();
        if (detached_child < 0)
            _exit(127);
        if (detached_child > 0)
            _exit(0);
        if (dup2(pipe_fds[0], STDIN_FILENO) < 0)
            _exit(127);
        if (pipe_fds[0] != STDIN_FILENO)
            close(pipe_fds[0]);
        close_bus_descriptor(runner);
        redirect_child_output();
        execvp(wl_copy_argv[0], wl_copy_argv);
        execvp(xclip_argv[0], xclip_argv);
        _exit(127);
    }

    close(pipe_fds[0]);
    size_t written = 0;
    const size_t path_length = strlen(path);
    while (written < path_length) {
        const ssize_t result = write(pipe_fds[1], path + written, path_length - written);
        if (result < 0) {
            if (errno == EINTR)
                continue;
            break;
        }
        if (result == 0)
            break;
        written += (size_t)result;
    }
    close(pipe_fds[1]);
    int status = 0;
    while (waitpid(first_child, &status, 0) < 0 && errno == EINTR) {
    }
    return 0;
}

static int method_run(sd_bus_message *message, void *userdata, sd_bus_error *ret_error)
{
    (void)ret_error;
    Runner *runner = userdata;
    const char *match_id = NULL;
    const char *action_id = NULL;
    int result = sd_bus_message_read(message, "ss", &match_id, &action_id);
    if (result <= 0)
        return result < 0 ? result : -EINVAL;
    if (match_id == NULL || strcmp(match_id, "cari-service-offline") == 0)
        return sd_bus_reply_method_return(message, "");

    if (action_id != NULL && strcmp(action_id, "copy-path") == 0) {
        (void)copy_path_to_clipboard(runner, match_id);
        return sd_bus_reply_method_return(message, "");
    }

    char *folder = NULL;
    const char *target = match_id;
    if (action_id != NULL && strcmp(action_id, "open-folder") == 0) {
        struct stat metadata;
        if (stat(match_id, &metadata) == 0 && S_ISDIR(metadata.st_mode)) {
            target = match_id;
        } else {
            folder = parent_directory(match_id);
            if (folder == NULL)
                return sd_bus_reply_method_return(message, "");
            target = folder;
        }
    } else if (action_id != NULL && action_id[0] != '\0') {
        return sd_bus_reply_method_return(message, "");
    } else {
        struct stat metadata;
        if (stat(match_id, &metadata) < 0)
            return sd_bus_reply_method_return(message, "");
    }

    char *argv[] = {(char *)"xdg-open", (char *)target, NULL};
    (void)spawn_detached(runner, argv, -1);
    free(folder);
    return sd_bus_reply_method_return(message, "");
}

static const sd_bus_vtable runner_vtable[] = {
    SD_BUS_VTABLE_START(0),
    SD_BUS_METHOD("Match", "s", "a(sssida{sv})", method_match, SD_BUS_VTABLE_UNPRIVILEGED),
    SD_BUS_METHOD("Actions", "", "a(sss)", method_actions, SD_BUS_VTABLE_UNPRIVILEGED),
    SD_BUS_METHOD("Run", "ss", "", method_run, SD_BUS_VTABLE_UNPRIVILEGED),
    SD_BUS_VTABLE_END,
};

int main(void)
{
    Runner runner = {0};
    const char *socket_path = getenv("CARI_SOCKET");
    if (socket_path == NULL || socket_path[0] == '\0')
        socket_path = DEFAULT_SOCKET_PATH;
    if (strlen(socket_path) >= sizeof(runner.socket_path)) {
        fprintf(stderr, "cari-krunner: CARI_SOCKET path is too long\n");
        return EXIT_FAILURE;
    }
    memcpy(runner.socket_path, socket_path, strlen(socket_path) + 1);

    int result = install_signal_handlers();
    if (result < 0) {
        fprintf(stderr, "cari-krunner: could not install signal handlers: %s\n", strerror(-result));
        return EXIT_FAILURE;
    }
    result = sd_bus_open_user(&runner.bus);
    if (result < 0) {
        fprintf(stderr, "cari-krunner: could not connect to the user D-Bus: %s\n", strerror(-result));
        return EXIT_FAILURE;
    }
    result = sd_bus_request_name(runner.bus, SERVICE_NAME, 0);
    if (result < 0) {
        fprintf(stderr, "cari-krunner: could not request %s: %s\n", SERVICE_NAME, strerror(-result));
        sd_bus_flush_close_unref(runner.bus);
        return EXIT_FAILURE;
    }

    sd_bus_slot *slot = NULL;
    result = sd_bus_add_object_vtable(
        runner.bus,
        &slot,
        OBJECT_PATH,
        INTERFACE_NAME,
        runner_vtable,
        &runner
    );
    if (result < 0) {
        fprintf(stderr, "cari-krunner: could not register runner object: %s\n", strerror(-result));
        sd_bus_flush_close_unref(runner.bus);
        return EXIT_FAILURE;
    }

    while (!stopping) {
        result = sd_bus_process(runner.bus, NULL);
        if (result < 0) {
            if (expected_bus_disconnect(result)) {
                result = 0;
                break;
            }
            fprintf(stderr, "cari-krunner: D-Bus processing failed: %s\n", strerror(-result));
            break;
        }
        if (result > 0)
            continue;
        result = sd_bus_wait(runner.bus, 1000000U);
        if (result < 0 && result != -EINTR) {
            if (expected_bus_disconnect(result)) {
                result = 0;
                break;
            }
            fprintf(stderr, "cari-krunner: D-Bus wait failed: %s\n", strerror(-result));
            break;
        }
    }

    sd_bus_slot_unref(slot);
    sd_bus_flush_close_unref(runner.bus);
    return result < 0 && result != -EINTR ? EXIT_FAILURE : EXIT_SUCCESS;
}
