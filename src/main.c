#define _GNU_SOURCE

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <linux/btrfs.h>
#include <linux/btrfs_tree.h>
#include <poll.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/fanotify.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <time.h>
#include <unistd.h>
#include <endian.h>
#include <stddef.h>

#define SEARCH_BUF_SIZE (64U * 1024U)
#define ROOT_INODE BTRFS_FIRST_FREE_OBJECTID
#define INITIAL_CAPACITY 64U
#define INITIAL_PATH_CAPACITY 64U
#define EVENT_BUFFER_SIZE (64U * 1024U)

typedef struct {
    uint64_t parent_tree_id;
    uint64_t tree_id;
    uint64_t parent_inode;
    char *name;
} RootRef;

typedef struct {
    uint64_t tree_id;
    bool read_only;
    char *prefix;
} Subvolume;

typedef struct {
    uint64_t tree_id;
    uint64_t inode;
    uint64_t parent_inode;
    char *name;
    char *path;
} Entry;

typedef struct {
    RootRef *items;
    size_t count;
    size_t capacity;
} RootRefList;

typedef struct {
    Subvolume *items;
    size_t count;
    size_t capacity;
} SubvolumeList;

typedef struct {
    Entry *items;
    size_t count;
    size_t capacity;
} EntryList;

typedef struct {
    struct {
        char *path;
        bool owned;
    } *items;
    size_t count;
    size_t capacity;
} PathIndex;

typedef struct {
    RootRefList *refs;
} RootRefContext;

typedef struct {
    uint64_t tree_id;
    EntryList *entries;
} EntryContext;

typedef struct {
    bool found;
    uint64_t latest_offset;
    uint64_t flags;
} RootItemContext;

typedef int (*SearchCallback)(const struct btrfs_ioctl_search_header *header,
                              const unsigned char *data,
                              void *context);

static volatile sig_atomic_t stop_requested = 0;

static void handle_signal(int signal_number)
{
    (void)signal_number;
    stop_requested = 1;
}

static double elapsed_seconds(const struct timespec *start,
                             const struct timespec *end)
{
    return (double)(end->tv_sec - start->tv_sec) +
           (double)(end->tv_nsec - start->tv_nsec) / 1000000000.0;
}

static int monotonic_now(struct timespec *time_value)
{
    if (clock_gettime(CLOCK_MONOTONIC, time_value) < 0) {
        perror("clock_gettime");
        return -1;
    }
    return 0;
}

static int install_signal_handlers(void)
{
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_handler = handle_signal;
    sigemptyset(&action.sa_mask);
    if (sigaction(SIGINT, &action, NULL) < 0 ||
        sigaction(SIGTERM, &action, NULL) < 0) {
        perror("sigaction");
        return -1;
    }
    return 0;
}

static bool checked_grow(void **items, size_t *capacity, size_t item_size)
{
    size_t new_capacity = *capacity == 0 ? INITIAL_CAPACITY : *capacity * 2U;
    if (new_capacity < *capacity || new_capacity > SIZE_MAX / item_size) {
        errno = ENOMEM;
        return false;
    }
    void *new_items = realloc(*items, new_capacity * item_size);
    if (new_items == NULL) {
        return false;
    }
    *items = new_items;
    *capacity = new_capacity;
    return true;
}

static char *duplicate_string(const char *text)
{
    size_t length = strlen(text);
    if (length == SIZE_MAX) {
        errno = ENOMEM;
        return NULL;
    }
    char *copy = malloc(length + 1U);
    if (copy != NULL) {
        memcpy(copy, text, length + 1U);
    }
    return copy;
}

static char *join_path(const char *base, const char *relative)
{
    const char *part = relative;
    while (*part == '/') {
        ++part;
    }

    size_t base_length = strlen(base);
    while (base_length > 1U && base[base_length - 1U] == '/') {
        --base_length;
    }
    size_t part_length = strlen(part);
    if (part_length == 0U) {
        char *copy = malloc(base_length + 1U);
        if (copy != NULL) {
            memcpy(copy, base, base_length);
            copy[base_length] = '\0';
        }
        return copy;
    }

    bool needs_separator = base_length == 0U || base[base_length - 1U] != '/';
    if (base_length > SIZE_MAX - part_length - (needs_separator ? 2U : 1U)) {
        errno = ENOMEM;
        return NULL;
    }
    size_t total = base_length + part_length + (needs_separator ? 1U : 0U);
    char *joined = malloc(total + 1U);
    if (joined == NULL) {
        return NULL;
    }
    memcpy(joined, base, base_length);
    size_t position = base_length;
    if (needs_separator) {
        joined[position++] = '/';
    }
    memcpy(joined + position, part, part_length);
    joined[position + part_length] = '\0';
    return joined;
}

static int append_root_ref(RootRefList *list, const RootRef *ref)
{
    if (list->count == list->capacity &&
        !checked_grow((void **)&list->items, &list->capacity,
                      sizeof(*list->items))) {
        return -1;
    }
    list->items[list->count++] = *ref;
    return 0;
}

static int append_subvolume(SubvolumeList *list, const Subvolume *subvolume)
{
    if (list->count == list->capacity &&
        !checked_grow((void **)&list->items, &list->capacity,
                      sizeof(*list->items))) {
        return -1;
    }
    list->items[list->count++] = *subvolume;
    return 0;
}

static int append_entry(EntryList *list, const Entry *entry)
{
    if (list->count == list->capacity &&
        !checked_grow((void **)&list->items, &list->capacity,
                      sizeof(*list->items))) {
        return -1;
    }
    list->items[list->count++] = *entry;
    return 0;
}

static int root_ref_callback(const struct btrfs_ioctl_search_header *header,
                             const unsigned char *data,
                             void *opaque)
{
    RootRefContext *context = opaque;
    if (header->len < sizeof(struct btrfs_root_ref)) {
        fprintf(stderr, "Malformed Btrfs root reference (item too short)\n");
        errno = EIO;
        return -1;
    }

    struct btrfs_root_ref root_ref;
    memcpy(&root_ref, data, sizeof(root_ref));
    size_t name_length = le16toh(root_ref.name_len);
    if (name_length == 0U ||
        name_length > (size_t)header->len - sizeof(root_ref) ||
        memchr(data + sizeof(root_ref), '\0', name_length) != NULL ||
        memchr(data + sizeof(root_ref), '/', name_length) != NULL) {
        fprintf(stderr, "Malformed Btrfs root reference name\n");
        errno = EIO;
        return -1;
    }

    char *name = malloc(name_length + 1U);
    if (name == NULL) {
        return -1;
    }
    memcpy(name, data + sizeof(root_ref), name_length);
    name[name_length] = '\0';

    RootRef ref = {
        .parent_tree_id = header->objectid,
        .tree_id = header->offset,
        .parent_inode = le64toh(root_ref.dirid),
        .name = name,
    };
    if (append_root_ref(context->refs, &ref) < 0) {
        free(name);
        return -1;
    }
    return 0;
}

static int root_item_callback(const struct btrfs_ioctl_search_header *header,
                              const unsigned char *data,
                              void *opaque)
{
    RootItemContext *context = opaque;
    const size_t flags_end = offsetof(struct btrfs_root_item, flags) +
                             sizeof(((struct btrfs_root_item *)0)->flags);
    if (header->len < flags_end) {
        fprintf(stderr, "Malformed Btrfs root item for tree %" PRIu64 "\n",
                (uint64_t)header->objectid);
        errno = EIO;
        return -1;
    }

    uint64_t raw_flags;
    memcpy(&raw_flags, data + offsetof(struct btrfs_root_item, flags),
           sizeof(raw_flags));
    if (!context->found || header->offset >= context->latest_offset) {
        context->found = true;
        context->latest_offset = header->offset;
        context->flags = le64toh(raw_flags);
    }
    return 0;
}

static int append_inode_ref(EntryList *entries, uint64_t tree_id,
                            uint64_t inode, uint64_t parent_inode,
                            const unsigned char *name, size_t name_length)
{
    if (inode == ROOT_INODE ||
        (name_length == 1U && name[0] == '.') ||
        (name_length == 2U && name[0] == '.' && name[1] == '.')) {
        return 0;
    }
    if (name_length == 0U || memchr(name, '\0', name_length) != NULL ||
        memchr(name, '/', name_length) != NULL) {
        fprintf(stderr, "Malformed Btrfs inode reference name\n");
        errno = EIO;
        return -1;
    }
    char *copy = malloc(name_length + 1U);
    if (copy == NULL) {
        return -1;
    }
    memcpy(copy, name, name_length);
    copy[name_length] = '\0';
    Entry entry = {
        .tree_id = tree_id,
        .inode = inode,
        .parent_inode = parent_inode,
        .name = copy,
        .path = NULL,
    };
    if (append_entry(entries, &entry) < 0) {
        free(copy);
        return -1;
    }
    return 0;
}

static int inode_ref_callback(const struct btrfs_ioctl_search_header *header,
                              const unsigned char *data,
                              void *opaque)
{
    EntryContext *context = opaque;
    size_t position = 0U;
    while (position < header->len) {
        if ((size_t)header->len - position < sizeof(struct btrfs_inode_ref)) {
            fprintf(stderr, "Malformed Btrfs inode reference item\n");
            errno = EIO;
            return -1;
        }

        struct btrfs_inode_ref inode_ref;
        memcpy(&inode_ref, data + position, sizeof(inode_ref));
        size_t name_length = le16toh(inode_ref.name_len);
        position += sizeof(inode_ref);
        if (name_length > (size_t)header->len - position) {
            fprintf(stderr, "Btrfs inode reference name exceeds its item\n");
            errno = EIO;
            return -1;
        }
        if (append_inode_ref(context->entries, context->tree_id,
                             header->objectid, header->offset,
                             data + position, name_length) < 0) {
            return -1;
        }
        position += name_length;
    }
    return 0;
}

static int scan_tree_items(int mount_fd, uint64_t tree_id, uint32_t type,
                           uint64_t min_objectid, uint64_t max_objectid,
                           SearchCallback callback, void *context)
{
    if (sizeof(struct btrfs_ioctl_search_args_v2) >
        SIZE_MAX - SEARCH_BUF_SIZE) {
        errno = ENOMEM;
        return -1;
    }
    size_t allocation_size = sizeof(struct btrfs_ioctl_search_args_v2) +
                             SEARCH_BUF_SIZE;
    struct btrfs_ioctl_search_args_v2 *args = calloc(1U, allocation_size);
    if (args == NULL) {
        return -1;
    }

    uint64_t cursor_objectid = min_objectid;
    uint64_t cursor_offset = 0U;
    uint32_t cursor_type = type;
    bool finished = false;
    int result = 0;
    while (!finished && !stop_requested) {
        memset(args, 0, allocation_size);
        args->buf_size = SEARCH_BUF_SIZE;
        args->key.tree_id = tree_id;
        args->key.min_objectid = cursor_objectid;
        args->key.max_objectid = max_objectid;
        args->key.min_offset = cursor_offset;
        args->key.max_offset = UINT64_MAX;
        args->key.min_transid = 0U;
        args->key.max_transid = UINT64_MAX;
        args->key.min_type = cursor_type;
        args->key.max_type = type;
        args->key.nr_items = UINT32_MAX;

        if (ioctl(mount_fd, BTRFS_IOC_TREE_SEARCH_V2, args) < 0) {
            if (errno == EOVERFLOW) {
                fprintf(stderr,
                        "Btrfs search item exceeds the %u-byte buffer\n",
                        SEARCH_BUF_SIZE);
            } else {
                perror("BTRFS_IOC_TREE_SEARCH_V2");
            }
            result = -1;
            break;
        }
        if (args->key.nr_items == 0U) {
            break;
        }
        if (args->key.nr_items >
            SEARCH_BUF_SIZE / sizeof(struct btrfs_ioctl_search_header)) {
            fprintf(stderr, "Btrfs search returned an invalid item count\n");
            errno = EIO;
            result = -1;
            break;
        }

        const unsigned char *buffer = (const unsigned char *)args->buf;
        size_t position = 0U;
        struct btrfs_ioctl_search_header last_header;
        bool have_last_header = false;
        for (uint32_t item = 0U; item < args->key.nr_items; ++item) {
            if (position > SEARCH_BUF_SIZE ||
                SEARCH_BUF_SIZE - position <
                    sizeof(struct btrfs_ioctl_search_header)) {
                fprintf(stderr, "Truncated Btrfs search result header\n");
                errno = EIO;
                result = -1;
                break;
            }
            struct btrfs_ioctl_search_header header;
            memcpy(&header, buffer + position, sizeof(header));
            position += sizeof(header);
            if ((size_t)header.len > SEARCH_BUF_SIZE - position) {
                fprintf(stderr, "Truncated Btrfs search result item\n");
                errno = EIO;
                result = -1;
                break;
            }
            if (header.objectid < min_objectid ||
                header.objectid > max_objectid) {
                fprintf(stderr, "Btrfs search returned an out-of-range key\n");
                errno = EIO;
                result = -1;
                break;
            }
            if (header.type == type &&
                callback(&header, buffer + position, context) < 0) {
                result = -1;
                break;
            }
            position += header.len;
            last_header = header;
            have_last_header = true;
        }
        if (result < 0) {
            break;
        }
        if (!have_last_header) {
            fprintf(stderr, "Btrfs search made no progress\n");
            errno = EIO;
            result = -1;
            break;
        }

        if (last_header.type > type) {
            if (last_header.objectid == max_objectid) {
                finished = true;
            } else {
                cursor_objectid = last_header.objectid + 1U;
                cursor_type = type;
                cursor_offset = 0U;
            }
        } else if (last_header.offset == UINT64_MAX) {
            if (last_header.type < type) {
                cursor_objectid = last_header.objectid;
                cursor_type = last_header.type + 1U;
                cursor_offset = 0U;
            } else if (last_header.objectid == max_objectid) {
                finished = true;
            } else {
                cursor_objectid = last_header.objectid + 1U;
                cursor_type = type;
                cursor_offset = 0U;
            }
        } else {
            cursor_objectid = last_header.objectid;
            cursor_type = last_header.type;
            cursor_offset = last_header.offset + 1U;
        }
    }
    free(args);
    if (stop_requested && result == 0) {
        return 1;
    }
    return result;
}

static Subvolume *find_subvolume(SubvolumeList *list, uint64_t tree_id)
{
    for (size_t i = 0U; i < list->count; ++i) {
        if (list->items[i].tree_id == tree_id) {
            return &list->items[i];
        }
    }
    return NULL;
}

static char *lookup_inode_path(int mount_fd, uint64_t tree_id,
                               uint64_t inode)
{
    struct btrfs_ioctl_ino_lookup_args args;
    memset(&args, 0, sizeof(args));
    args.treeid = tree_id;
    args.objectid = inode;
    if (ioctl(mount_fd, BTRFS_IOC_INO_LOOKUP, &args) < 0) {
        perror("BTRFS_IOC_INO_LOOKUP");
        return NULL;
    }
    if (memchr(args.name, '\0', sizeof(args.name)) == NULL) {
        fprintf(stderr, "Btrfs inode lookup returned an unterminated path\n");
        errno = EIO;
        return NULL;
    }
    return duplicate_string(args.name);
}

static int read_subvolume_flags(int mount_fd, uint64_t tree_id,
                                uint64_t *flags)
{
    RootItemContext context = {0};
    int result = scan_tree_items(mount_fd, BTRFS_ROOT_TREE_OBJECTID,
                                 BTRFS_ROOT_ITEM_KEY, tree_id, tree_id,
                                 root_item_callback, &context);
    if (result != 0) {
        return result;
    }
    if (!context.found) {
        fprintf(stderr, "No Btrfs root item found for tree %" PRIu64 "\n",
                tree_id);
        errno = ENOENT;
        return -1;
    }
    *flags = context.flags;
    return 0;
}

static int discover_subvolumes(int mount_fd, uint64_t mounted_tree_id,
                               const char *mount_path, bool include_snapshots,
                               RootRefList *root_refs,
                               SubvolumeList *subvolumes)
{
    RootRefContext context = {.refs = root_refs};
    int result = scan_tree_items(mount_fd, BTRFS_ROOT_TREE_OBJECTID,
                                 BTRFS_ROOT_REF_KEY, 0U, UINT64_MAX,
                                 root_ref_callback, &context);
    if (result != 0) {
        return result;
    }

    Subvolume root = {
        .tree_id = mounted_tree_id,
        .read_only = false,
        .prefix = duplicate_string(mount_path),
    };
    if (root.prefix == NULL || append_subvolume(subvolumes, &root) < 0) {
        free(root.prefix);
        return -1;
    }

    bool progress = true;
    while (progress && !stop_requested) {
        progress = false;
        for (size_t i = 0U; i < root_refs->count; ++i) {
            RootRef *ref = &root_refs->items[i];
            Subvolume *parent = find_subvolume(subvolumes,
                                               ref->parent_tree_id);
            if (parent == NULL || find_subvolume(subvolumes, ref->tree_id) !=
                                  NULL) {
                continue;
            }

            char *parent_directory = lookup_inode_path(
                mount_fd, ref->parent_tree_id, ref->parent_inode);
            if (parent_directory == NULL) {
                return -1;
            }
            char *directory_path = join_path(parent->prefix, parent_directory);
            free(parent_directory);
            if (directory_path == NULL) {
                return -1;
            }
            char *prefix = join_path(directory_path, ref->name);
            free(directory_path);
            if (prefix == NULL) {
                return -1;
            }

            Subvolume child = {
                .tree_id = ref->tree_id,
                .read_only = false,
                .prefix = prefix,
            };
            if (append_subvolume(subvolumes, &child) < 0) {
                free(prefix);
                return -1;
            }
            progress = true;
        }
    }

    for (size_t i = 0U; i < subvolumes->count && !stop_requested; ++i) {
        uint64_t flags = 0U;
        result = read_subvolume_flags(mount_fd, subvolumes->items[i].tree_id,
                                      &flags);
        if (result != 0) {
            return result;
        }
        subvolumes->items[i].read_only =
            (flags & BTRFS_ROOT_SUBVOL_RDONLY) != 0U;
    }

    if (!include_snapshots) {
        size_t write_index = 0U;
        for (size_t i = 0U; i < subvolumes->count; ++i) {
            if (subvolumes->items[i].read_only) {
                free(subvolumes->items[i].prefix);
                continue;
            }
            if (write_index != i) {
                subvolumes->items[write_index] = subvolumes->items[i];
            }
            ++write_index;
        }
        subvolumes->count = write_index;
    }
    return stop_requested ? 1 : 0;
}

static int inode_hash_insert(size_t *table, size_t table_size,
                             const EntryList *entries, size_t entry_index)
{
    const Entry *entry = &entries->items[entry_index];
    uint64_t value = entry->tree_id ^
                     (entry->inode + UINT64_C(0x9e3779b97f4a7c15) +
                      (entry->tree_id << 6U) + (entry->tree_id >> 2U));
    value ^= value >> 30U;
    value *= UINT64_C(0xbf58476d1ce4e5b9);
    value ^= value >> 27U;
    value *= UINT64_C(0x94d049bb133111eb);
    value ^= value >> 31U;
    size_t slot = (size_t)value & (table_size - 1U);
    while (table[slot] != 0U) {
        size_t existing_index = table[slot] - 1U;
        const Entry *existing = &entries->items[existing_index];
        if (existing->tree_id == entry->tree_id &&
            existing->inode == entry->inode) {
            return 0;
        }
        slot = (slot + 1U) & (table_size - 1U);
    }
    table[slot] = entry_index + 1U;
    return 0;
}

static size_t inode_hash_find(const size_t *table, size_t table_size,
                              const EntryList *entries, uint64_t tree_id,
                              uint64_t inode)
{
    uint64_t value = tree_id ^
                     (inode + UINT64_C(0x9e3779b97f4a7c15) +
                      (tree_id << 6U) + (tree_id >> 2U));
    value ^= value >> 30U;
    value *= UINT64_C(0xbf58476d1ce4e5b9);
    value ^= value >> 27U;
    value *= UINT64_C(0x94d049bb133111eb);
    value ^= value >> 31U;
    size_t slot = (size_t)value & (table_size - 1U);
    while (table[slot] != 0U) {
        size_t index = table[slot] - 1U;
        const Entry *entry = &entries->items[index];
        if (entry->tree_id == tree_id && entry->inode == inode) {
            return index;
        }
        slot = (slot + 1U) & (table_size - 1U);
    }
    return SIZE_MAX;
}

static int reconstruct_paths(EntryList *entries,
                             const SubvolumeList *subvolumes)
{
    if (entries->count > SIZE_MAX / 2U) {
        errno = ENOMEM;
        return -1;
    }
    size_t table_size = 16U;
    while (table_size < entries->count * 2U) {
        if (table_size > SIZE_MAX / 2U) {
            errno = ENOMEM;
            return -1;
        }
        table_size *= 2U;
    }
    if (table_size > SIZE_MAX / sizeof(size_t)) {
        errno = ENOMEM;
        return -1;
    }
    size_t *table = calloc(table_size, sizeof(*table));
    size_t *chain = malloc((entries->count == 0U ? 1U : entries->count) *
                           sizeof(*chain));
    if (table == NULL || chain == NULL) {
        free(table);
        free(chain);
        return -1;
    }

    for (size_t i = 0U; i < entries->count; ++i) {
        inode_hash_insert(table, table_size, entries, i);
    }

    int result = 0;
    for (size_t i = 0U; i < entries->count; ++i) {
        const Entry *entry = &entries->items[i];
        const Subvolume *subvolume = NULL;
        for (size_t j = 0U; j < subvolumes->count; ++j) {
            if (subvolumes->items[j].tree_id == entry->tree_id) {
                subvolume = &subvolumes->items[j];
                break;
            }
        }
        if (subvolume == NULL) {
            fprintf(stderr, "Missing mount path for Btrfs tree %" PRIu64 "\n",
                    entry->tree_id);
            errno = EIO;
            result = -1;
            break;
        }

        size_t chain_length = 0U;
        size_t current_index = i;
        while (true) {
            if (chain_length >= entries->count) {
                fprintf(stderr, "Cycle in Btrfs inode reference parents\n");
                errno = ELOOP;
                result = -1;
                break;
            }
            chain[chain_length++] = current_index;
            uint64_t parent_inode = entries->items[current_index].parent_inode;
            if (parent_inode == ROOT_INODE) {
                break;
            }
            current_index = inode_hash_find(table, table_size, entries,
                                            entry->tree_id, parent_inode);
            if (current_index == SIZE_MAX) {
                fprintf(stderr,
                        "Missing parent inode %" PRIu64
                        " in Btrfs tree %" PRIu64 "\n",
                        parent_inode, entry->tree_id);
                errno = ENOENT;
                result = -1;
                break;
            }
        }
        if (result < 0) {
            break;
        }

        char *path = duplicate_string(subvolume->prefix);
        if (path == NULL) {
            result = -1;
            break;
        }
        for (size_t j = chain_length; j > 0U; --j) {
            char *next = join_path(path, entries->items[chain[j - 1U]].name);
            free(path);
            if (next == NULL) {
                result = -1;
                break;
            }
            path = next;
        }
        if (result < 0) {
            free(path);
            break;
        }
        entries->items[i].path = path;
    }

    free(chain);
    free(table);
    return result;
}

static bool contains_case_insensitive(const char *text, const char *needle)
{
    if (*needle == '\0') {
        return true;
    }
    size_t needle_length = strlen(needle);
    for (const char *candidate = text; *candidate != '\0'; ++candidate) {
        if (strncasecmp(candidate, needle, needle_length) == 0) {
            return true;
        }
    }
    return false;
}

static int path_index_add(PathIndex *index, const char *path)
{
    for (size_t i = 0U; i < index->count; ++i) {
        if (strcmp(index->items[i].path, path) == 0) {
            return 0;
        }
    }
    if (index->count == index->capacity) {
        size_t new_capacity = index->capacity == 0U
                                  ? INITIAL_PATH_CAPACITY
                                  : index->capacity * 2U;
        if (new_capacity < index->capacity ||
            new_capacity > SIZE_MAX / sizeof(*index->items)) {
            errno = ENOMEM;
            return -1;
        }
        void *new_items = realloc(index->items,
                                  new_capacity * sizeof(*index->items));
        if (new_items == NULL) {
            return -1;
        }
        index->items = new_items;
        index->capacity = new_capacity;
    }
    char *copy = duplicate_string(path);
    if (copy == NULL) {
        return -1;
    }
    index->items[index->count].path = copy;
    index->items[index->count].owned = true;
    ++index->count;
    return 0;
}

static bool path_is_at_or_below(const char *path, const char *prefix)
{
    size_t prefix_length = strlen(prefix);
    if (strncmp(path, prefix, prefix_length) != 0) {
        return false;
    }
    if (prefix_length == 1U && prefix[0] == '/') {
        return true;
    }
    return path[prefix_length] == '\0' || path[prefix_length] == '/';
}

static void path_index_remove(PathIndex *index, const char *path,
                              bool remove_descendants)
{
    size_t write_index = 0U;
    for (size_t i = 0U; i < index->count; ++i) {
        bool should_remove = remove_descendants
                                 ? path_is_at_or_below(index->items[i].path,
                                                       path)
                                 : strcmp(index->items[i].path, path) == 0;
        if (should_remove) {
            if (index->items[i].owned) {
                free(index->items[i].path);
            }
        } else {
            index->items[write_index++] = index->items[i];
        }
    }
    index->count = write_index;
}

static int initialize_path_index(PathIndex *index, const EntryList *entries)
{
    if (entries->count > SIZE_MAX / sizeof(*index->items)) {
        errno = ENOMEM;
        return -1;
    }
    if (entries->count > index->capacity) {
        void *new_items = realloc(index->items,
                                  entries->count * sizeof(*index->items));
        if (new_items == NULL && entries->count != 0U) {
            return -1;
        }
        index->items = new_items;
        index->capacity = entries->count;
    }
    for (size_t i = 0U; i < entries->count; ++i) {
        if (entries->items[i].path == NULL) {
            continue;
        }
        index->items[index->count].path = entries->items[i].path;
        index->items[index->count].owned = false;
        ++index->count;
    }
    return 0;
}

static int path_index_rename(PathIndex *index, const char *old_path,
                             const char *new_path)
{
    bool found = false;
    size_t old_length = strlen(old_path);
    for (size_t i = 0U; i < index->count; ++i) {
        char *path = index->items[i].path;
        if (!path_is_at_or_below(path, old_path)) {
            continue;
        }
        const char *suffix = path + old_length;
        char *replacement = join_path(new_path, suffix);
        if (replacement == NULL) {
            return -1;
        }
        if (index->items[i].owned) {
            free(index->items[i].path);
        }
        index->items[i].path = replacement;
        index->items[i].owned = true;
        found = true;
    }
    if (!found) {
        return path_index_add(index, new_path);
    }
    return 0;
}

static char *read_fd_path(int fd)
{
    size_t capacity = 256U;
    while (capacity <= SIZE_MAX / 2U) {
        char *buffer = malloc(capacity + 1U);
        if (buffer == NULL) {
            return NULL;
        }
        char proc_path[64];
        int written = snprintf(proc_path, sizeof(proc_path),
                               "/proc/self/fd/%d", fd);
        if (written < 0 || (size_t)written >= sizeof(proc_path)) {
            free(buffer);
            errno = EOVERFLOW;
            return NULL;
        }
        ssize_t length = readlink(proc_path, buffer, capacity);
        if (length < 0) {
            int saved_errno = errno;
            free(buffer);
            errno = saved_errno;
            return NULL;
        }
        if ((size_t)length < capacity) {
            buffer[length] = '\0';
            return buffer;
        }
        free(buffer);
        capacity *= 2U;
    }
    errno = ENAMETOOLONG;
    return NULL;
}

static int open_parent_handle(int mount_fd,
                              const struct fanotify_event_info_fid *fid,
                              size_t available, const char *name,
                              char **full_path)
{
    const size_t fixed_size =
        offsetof(struct fanotify_event_info_fid, handle) +
        offsetof(struct file_handle, f_handle);
    if (available < fixed_size) {
        fprintf(stderr, "Truncated fanotify file handle\n");
        errno = EIO;
        return -1;
    }

    struct file_handle handle_header;
    memcpy(&handle_header, fid->handle, offsetof(struct file_handle, f_handle));
    size_t handle_bytes = handle_header.handle_bytes;
    if (handle_bytes > available - fixed_size) {
        fprintf(stderr, "Fanotify file handle exceeds its info record\n");
        errno = EIO;
        return -1;
    }
    if (handle_bytes > SIZE_MAX - sizeof(struct file_handle)) {
        errno = ENOMEM;
        return -1;
    }
    struct file_handle *handle = malloc(sizeof(*handle) + handle_bytes);
    if (handle == NULL) {
        return -1;
    }
    handle->handle_bytes = (unsigned int)handle_bytes;
    handle->handle_type = handle_header.handle_type;
    memcpy(handle->f_handle, fid->handle + offsetof(struct file_handle, f_handle),
           handle_bytes);

    int parent_fd = open_by_handle_at(mount_fd, handle,
                                      O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    int saved_errno = errno;
    free(handle);
    if (parent_fd < 0) {
        errno = saved_errno;
        return -1;
    }
    char *parent_path = read_fd_path(parent_fd);
    saved_errno = errno;
    close(parent_fd);
    if (parent_path == NULL) {
        errno = saved_errno;
        return -1;
    }
    *full_path = join_path(parent_path, name);
    free(parent_path);
    return *full_path == NULL ? -1 : 0;
}

static int event_name_path(int mount_fd,
                           const struct fanotify_event_info_fid *fid,
                           size_t info_length, char **full_path)
{
    const size_t fid_fixed =
        offsetof(struct fanotify_event_info_fid, handle) +
        offsetof(struct file_handle, f_handle);
    if (info_length < fid_fixed) {
        fprintf(stderr, "Truncated fanotify name record\n");
        errno = EIO;
        return -1;
    }
    struct file_handle handle_header;
    memcpy(&handle_header, fid->handle, offsetof(struct file_handle, f_handle));
    size_t handle_bytes = handle_header.handle_bytes;
    if (handle_bytes > info_length - fid_fixed) {
        fprintf(stderr, "Fanotify file handle exceeds its name record\n");
        errno = EIO;
        return -1;
    }
    size_t name_offset = fid_fixed + handle_bytes;
    if (name_offset >= info_length) {
        fprintf(stderr, "Fanotify name is missing\n");
        errno = EIO;
        return -1;
    }
    const char *name = (const char *)fid->handle +
                       offsetof(struct file_handle, f_handle) + handle_bytes;
    size_t name_available = info_length - name_offset;
    const char *terminator = memchr(name, '\0', name_available);
    if (terminator == NULL || terminator == name) {
        fprintf(stderr, "Malformed fanotify event name\n");
        errno = EIO;
        return -1;
    }
    return open_parent_handle(mount_fd, fid, info_length, name, full_path);
}

static int process_event(int mount_fd, PathIndex *index,
                         const struct fanotify_event_metadata *metadata,
                         const unsigned char *event_data,
                         size_t event_length, const char *search_term)
{
    if ((metadata->mask & FAN_Q_OVERFLOW) != 0U) {
        fprintf(stderr,
                "fanotify queue overflow: live index may be incomplete\n");
        return 0;
    }

    char *single_path = NULL;
    char *old_path = NULL;
    char *new_path = NULL;
    size_t position = metadata->metadata_len;
    while (position < event_length) {
        if (event_length - position <
            sizeof(struct fanotify_event_info_header)) {
            fprintf(stderr, "Truncated fanotify info header\n");
            errno = EIO;
            goto error;
        }
        struct fanotify_event_info_header info_header;
        memcpy(&info_header, event_data + position, sizeof(info_header));
        if (info_header.len < sizeof(info_header) ||
            info_header.len > event_length - position) {
            fprintf(stderr, "Invalid fanotify info record length\n");
            errno = EIO;
            goto error;
        }

        if (info_header.info_type == FAN_EVENT_INFO_TYPE_DFID_NAME ||
            info_header.info_type == FAN_EVENT_INFO_TYPE_OLD_DFID_NAME ||
            info_header.info_type == FAN_EVENT_INFO_TYPE_NEW_DFID_NAME) {
            if (info_header.len < sizeof(struct fanotify_event_info_fid)) {
                fprintf(stderr, "Truncated fanotify DFID_NAME record\n");
                errno = EIO;
                goto error;
            }
            const struct fanotify_event_info_fid *fid =
                (const struct fanotify_event_info_fid *)(event_data + position);
            char *path = NULL;
            if (event_name_path(mount_fd, fid, info_header.len, &path) < 0) {
                perror("resolve fanotify parent handle");
                position += info_header.len;
                continue;
            }
            char **destination =
                info_header.info_type == FAN_EVENT_INFO_TYPE_OLD_DFID_NAME
                    ? &old_path
                : info_header.info_type == FAN_EVENT_INFO_TYPE_NEW_DFID_NAME
                    ? &new_path
                    : &single_path;
            free(*destination);
            *destination = path;
        }
        position += info_header.len;
    }

    if (old_path != NULL && new_path != NULL) {
        if (path_index_rename(index, old_path, new_path) < 0) {
            perror("update live path index for rename");
            goto error;
        }
        if (search_term == NULL ||
            contains_case_insensitive(old_path, search_term) ||
            contains_case_insensitive(new_path, search_term)) {
            printf("RENAME %s -> %s\n", old_path, new_path);
            fflush(stdout);
        }
    } else {
        char *paths[] = {old_path, new_path, single_path};
        for (size_t i = 0U; i < sizeof(paths) / sizeof(paths[0]); ++i) {
            char *path = paths[i];
            if (path == NULL) {
                continue;
            }
            bool is_old_name = path == old_path && old_path != NULL;
            bool is_new_name = path == new_path && new_path != NULL;
            bool remove_entry =
                is_old_name ||
                (!is_new_name &&
                 (metadata->mask & (FAN_DELETE | FAN_MOVED_FROM)) != 0U);
            bool add_entry =
                is_new_name ||
                (!is_old_name &&
                 (metadata->mask & (FAN_CREATE | FAN_MOVED_TO)) != 0U);
            if (remove_entry) {
                path_index_remove(index, path, true);
            }
            if (add_entry && path_index_add(index, path) < 0) {
                perror("update live path index");
                goto error;
            }
            if (search_term == NULL ||
                contains_case_insensitive(path, search_term)) {
                const char *event_name =
                    is_old_name ? "RENAME_FROM"
                    : is_new_name ? "RENAME_TO"
                    : (metadata->mask & FAN_CREATE) != 0U ? "CREATE"
                    : (metadata->mask & FAN_DELETE) != 0U ? "DELETE"
                    : (metadata->mask & FAN_MOVED_FROM) != 0U ? "MOVED_FROM"
                    : (metadata->mask & FAN_MOVED_TO) != 0U ? "MOVED_TO"
                                                            : "EVENT";
                printf("%s %s\n", event_name, path);
                fflush(stdout);
            }
        }
    }
    free(single_path);
    free(old_path);
    free(new_path);
    return 0;

error:
    free(single_path);
    free(old_path);
    free(new_path);
    return -1;
}

static int watch_filesystem(int mount_fd, const char *search_term,
                            PathIndex *index)
{
    int fanotify_fd = fanotify_init(FAN_CLASS_NOTIF | FAN_REPORT_DFID_NAME,
                                    O_RDONLY | O_CLOEXEC | O_NONBLOCK);
    if (fanotify_fd < 0) {
        perror("fanotify_init (DFID_NAME support may require a newer kernel)");
        return -1;
    }

    uint64_t event_mask = FAN_CREATE | FAN_DELETE | FAN_MOVED_FROM |
                          FAN_MOVED_TO | FAN_RENAME;
    if (fanotify_mark(fanotify_fd, FAN_MARK_ADD | FAN_MARK_FILESYSTEM,
                      event_mask, mount_fd, NULL) < 0) {
        int mark_error = errno;
        if (mark_error == EINVAL || mark_error == EOPNOTSUPP ||
            mark_error == ENOSYS) {
            fprintf(stderr,
                    "FAN_RENAME unsupported; watching paired move events\n");
            event_mask &= ~((uint64_t)FAN_RENAME);
            if (fanotify_mark(fanotify_fd,
                              FAN_MARK_ADD | FAN_MARK_FILESYSTEM, event_mask,
                              mount_fd, NULL) == 0) {
                mark_error = 0;
            } else {
                mark_error = errno;
            }
        }
        if (mark_error != 0) {
            errno = mark_error;
            perror("fanotify_mark (filesystem monitoring may require privileges)");
            close(fanotify_fd);
            return -1;
        }
    }

    unsigned char buffer[EVENT_BUFFER_SIZE];
    while (!stop_requested) {
        struct pollfd descriptor = {
            .fd = fanotify_fd,
            .events = POLLIN,
            .revents = 0,
        };
        int poll_result = poll(&descriptor, 1U, -1);
        if (poll_result < 0) {
            if (errno == EINTR && stop_requested) {
                break;
            }
            if (errno == EINTR) {
                continue;
            }
            perror("poll fanotify");
            close(fanotify_fd);
            return -1;
        }
        if ((descriptor.revents & (POLLERR | POLLHUP | POLLNVAL)) != 0) {
            fprintf(stderr, "fanotify descriptor reported an error\n");
            close(fanotify_fd);
            errno = EIO;
            return -1;
        }
        ssize_t bytes_read = read(fanotify_fd, buffer, sizeof(buffer));
        if (bytes_read < 0) {
            if (errno == EINTR && stop_requested) {
                break;
            }
            if (errno == EAGAIN || errno == EINTR) {
                continue;
            }
            perror("read fanotify events");
            close(fanotify_fd);
            return -1;
        }
        if (bytes_read == 0) {
            continue;
        }

        size_t position = 0U;
        size_t available = (size_t)bytes_read;
        while (position < available) {
            if (available - position <
                sizeof(struct fanotify_event_metadata)) {
                fprintf(stderr, "Truncated fanotify event metadata\n");
                close(fanotify_fd);
                errno = EIO;
                return -1;
            }
            struct fanotify_event_metadata metadata;
            memcpy(&metadata, buffer + position, sizeof(metadata));
            if (metadata.vers != FANOTIFY_METADATA_VERSION ||
                metadata.metadata_len < sizeof(metadata) ||
                metadata.event_len < metadata.metadata_len ||
                metadata.event_len > available - position) {
                fprintf(stderr, "Invalid fanotify event metadata\n");
                close(fanotify_fd);
                errno = EIO;
                return -1;
            }
            int event_result = process_event(
                mount_fd, index, &metadata, buffer + position,
                metadata.event_len, search_term);
            if (metadata.fd >= 0 && metadata.fd != FAN_NOFD) {
                close(metadata.fd);
            }
            if (event_result < 0) {
                close(fanotify_fd);
                return -1;
            }
            position += metadata.event_len;
        }
    }

    close(fanotify_fd);
    return 0;
}

static void free_root_refs(RootRefList *root_refs)
{
    for (size_t i = 0U; i < root_refs->count; ++i) {
        free(root_refs->items[i].name);
    }
    free(root_refs->items);
}

static void free_subvolumes(SubvolumeList *subvolumes)
{
    for (size_t i = 0U; i < subvolumes->count; ++i) {
        free(subvolumes->items[i].prefix);
    }
    free(subvolumes->items);
}

static void free_entries(EntryList *entries)
{
    for (size_t i = 0U; i < entries->count; ++i) {
        free(entries->items[i].name);
        free(entries->items[i].path);
    }
    free(entries->items);
}

static void free_path_index(PathIndex *index)
{
    for (size_t i = 0U; i < index->count; ++i) {
        if (index->items[i].owned) {
            free(index->items[i].path);
        }
    }
    free(index->items);
}

static void usage(const char *program)
{
    fprintf(stderr,
            "Usage: %s <Btrfs-mount-point> [search-substring] [--watch] "
            "[--include-snapshots]\n"
            "Watching DFID_NAME events may require CAP_DAC_READ_SEARCH; "
            "Btrfs metadata access may require elevated privileges.\n",
            program);
}

int main(int argc, char **argv)
{
    if (argc < 2) {
        usage(argv[0]);
        return EXIT_FAILURE;
    }

    const char *mount_argument = argv[1];
    const char *search_term = NULL;
    bool watch = false;
    bool include_snapshots = false;
    for (int i = 2; i < argc; ++i) {
        if (strcmp(argv[i], "--watch") == 0) {
            watch = true;
        } else if (strcmp(argv[i], "--include-snapshots") == 0) {
            include_snapshots = true;
        } else if (argv[i][0] == '-') {
            fprintf(stderr, "Unknown option: %s\n", argv[i]);
            usage(argv[0]);
            return EXIT_FAILURE;
        } else if (search_term == NULL) {
            search_term = argv[i];
        } else {
            fprintf(stderr, "Only one search substring may be provided\n");
            usage(argv[0]);
            return EXIT_FAILURE;
        }
    }

    if (install_signal_handlers() < 0) {
        return EXIT_FAILURE;
    }

    int exit_status = EXIT_FAILURE;
    int mount_fd = -1;
    char *mount_path = NULL;
    RootRefList root_refs = {0};
    SubvolumeList subvolumes = {0};
    EntryList entries = {0};
    PathIndex path_index = {0};

    struct timespec total_start;
    if (monotonic_now(&total_start) < 0) {
        goto cleanup;
    }

    mount_fd = open(mount_argument, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (mount_fd < 0) {
        perror("open Btrfs mount point");
        goto cleanup;
    }
    mount_path = realpath(mount_argument, NULL);
    if (mount_path == NULL) {
        perror("realpath Btrfs mount point");
        goto cleanup;
    }

    struct btrfs_ioctl_get_subvol_info_args mount_info;
    memset(&mount_info, 0, sizeof(mount_info));
    if (ioctl(mount_fd, BTRFS_IOC_GET_SUBVOL_INFO, &mount_info) < 0) {
        perror("BTRFS_IOC_GET_SUBVOL_INFO (is this a Btrfs mount?)");
        goto cleanup;
    }

    struct timespec discovery_start;
    struct timespec discovery_end;
    struct timespec scan_start;
    struct timespec scan_end;
    struct timespec hash_start;
    struct timespec hash_end;
    if (monotonic_now(&discovery_start) < 0) {
        goto cleanup;
    }
    int result = discover_subvolumes(mount_fd, mount_info.treeid, mount_path,
                                     include_snapshots, &root_refs,
                                     &subvolumes);
    if (result != 0) {
        if (result < 0) {
            goto cleanup;
        }
        exit_status = EXIT_SUCCESS;
        goto cleanup;
    }
    if (monotonic_now(&discovery_end) < 0) {
        goto cleanup;
    }
    size_t active_subvolumes = subvolumes.count;
    fprintf(stderr,
            "subvolume discovery: %.3f s (%zu indexed subvolumes; "
            "%zu root references)\n",
            elapsed_seconds(&discovery_start, &discovery_end),
            active_subvolumes, root_refs.count);

    if (monotonic_now(&scan_start) < 0) {
        goto cleanup;
    }
    for (size_t i = 0U; i < subvolumes.count && !stop_requested; ++i) {
        EntryContext context = {
            .tree_id = subvolumes.items[i].tree_id,
            .entries = &entries,
        };
        result = scan_tree_items(mount_fd, subvolumes.items[i].tree_id,
                                 BTRFS_INODE_REF_KEY, 0U, UINT64_MAX,
                                 inode_ref_callback, &context);
        if (result != 0) {
            if (result < 0) {
                goto cleanup;
            }
            exit_status = EXIT_SUCCESS;
            goto cleanup;
        }
    }
    if (monotonic_now(&scan_end) < 0) {
        goto cleanup;
    }
    fprintf(stderr, "B-tree metadata scan: %.3f s (%zu indexed entries)\n",
            elapsed_seconds(&scan_start, &scan_end), entries.count);

    if (monotonic_now(&hash_start) < 0) {
        goto cleanup;
    }
    if (reconstruct_paths(&entries, &subvolumes) < 0) {
        perror("reconstruct Btrfs paths");
        goto cleanup;
    }
    if (initialize_path_index(&path_index, &entries) < 0) {
        perror("initialize path index");
        goto cleanup;
    }
    if (monotonic_now(&hash_end) < 0) {
        goto cleanup;
    }
    fprintf(stderr, "hash map and path reconstruction: %.3f s\n",
            elapsed_seconds(&hash_start, &hash_end));

    size_t printed = 0U;
    size_t match_count = 0U;
    for (size_t i = 0U; i < entries.count; ++i) {
        const char *path = entries.items[i].path;
        if (search_term != NULL &&
            !contains_case_insensitive(path, search_term)) {
            continue;
        }
        ++match_count;
        if (search_term != NULL || printed < 25U) {
            puts(path);
            ++printed;
        }
    }
    if (search_term != NULL) {
        fprintf(stderr, "matching entries: %zu\n", match_count);
    }

    struct timespec total_end;
    if (monotonic_now(&total_end) < 0) {
        goto cleanup;
    }
    fprintf(stderr, "total indexing time: %.3f s; total indexed entries: %zu\n",
            elapsed_seconds(&total_start, &total_end), entries.count);

    exit_status = EXIT_SUCCESS;
    if (watch && !stop_requested) {
        fprintf(stderr, "watching for filesystem changes; press Ctrl-C to stop\n");
        if (watch_filesystem(mount_fd, search_term, &path_index) < 0) {
            exit_status = EXIT_FAILURE;
        }
    }

cleanup:
    free_path_index(&path_index);
    free_entries(&entries);
    free_subvolumes(&subvolumes);
    free_root_refs(&root_refs);
    free(mount_path);
    if (mount_fd >= 0) {
        close(mount_fd);
    }
    return exit_status;
}
