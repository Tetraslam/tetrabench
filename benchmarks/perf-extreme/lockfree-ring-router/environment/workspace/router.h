#ifndef ROUTER_H
#define ROUTER_H

/* Public contract. The verifier compiles router.c against its own copy of this
 * file, so changes made here have no effect on grading. */

#include <stddef.h>
#include <stdint.h>

#define ROUTER_MAX_THREADS 16    /* producers, and separately consumers */
#define ROUTER_MAX_CAPACITY 4096 /* events per (producer, consumer) pair */
#define ROUTER_MAX_TOPIC 63      /* bytes, for topics and for patterns */

enum { ROUTER_OK = 0, ROUTER_CLOSED = -1, ROUTER_EINVAL = -2, ROUTER_ENOENT = -3 };

typedef struct router router_t;

typedef struct {
    uint64_t data[2];
    uint32_t producer;
    uint32_t topic_len;
    char topic[ROUTER_MAX_TOPIC + 1]; /* NUL-terminated copy */
} router_event;

/* NULL if an argument is 0 or above its maximum. */
router_t *router_create(uint32_t producers, uint32_t consumers, uint32_t capacity);
void router_destroy(router_t *r);

int router_subscribe(router_t *r, uint32_t consumer, const char *pattern);
int router_unsubscribe(router_t *r, uint32_t consumer, const char *pattern);

int router_publish(router_t *r, uint32_t producer, const char *topic, size_t topic_len,
                   const uint64_t data[2]);
size_t router_recv(router_t *r, uint32_t consumer, router_event *out, size_t max);
void router_close(router_t *r);

/* Provided by platform.c. platform_wait sleeps while *word == expected; it may
 * return early. platform_wake wakes up to `count` sleepers on `word`. */
void platform_wait(_Atomic uint32_t *word, uint32_t expected);
void platform_wake(_Atomic uint32_t *word, int count);

#endif
