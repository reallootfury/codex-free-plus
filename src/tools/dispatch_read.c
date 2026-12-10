/* The fd and destination are exclusively owned by the asynchronous operation.
 * dispatch_read relinquishes control of fd before enqueuing its single handler.
 * The Rust completion callback releases the buffer and admission permit. */
#include <dispatch/dispatch.h>
#include <errno.h>
#include <stdint.h>
#include <string.h>
#include <unistd.h>

typedef void (*completion_fn)(void *, size_t, int);

void cf_dispatch_read(int fd, uint8_t *buffer, size_t length,
                      void *context, completion_fn complete) {
    dispatch_read(fd, length, dispatch_get_global_queue(QOS_CLASS_UTILITY, 0),
        ^(dispatch_data_t data, int error) {
            size_t size = data ? dispatch_data_get_size(data) : 0;
            if (!error && size > length) error = EOVERFLOW;
            if (!error && size && !dispatch_data_apply(data,
                ^bool(dispatch_data_t region, size_t offset, const void *bytes, size_t count) {
                    (void)region;
                    if (offset > length || count > length - offset) return false;
                    memcpy(buffer + offset, bytes, count);
                    return true;
                })) error = EOVERFLOW;
            close(fd); /* never retry close: descriptor may already be recycled */
            complete(context, error ? 0 : size, error);
        });
}
