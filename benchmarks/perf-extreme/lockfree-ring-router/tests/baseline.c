#include "router.h"

#include <pthread.h>
#include <stdlib.h>
#include <string.h>

typedef struct sub {
    struct sub *next;
    uint32_t consumer;
    char pattern[ROUTER_MAX_TOPIC + 1];
} sub;

typedef struct node {
    struct node *next;
    router_event event;
} node;

struct router {
    pthread_mutex_t lock;
    pthread_cond_t changed;
    uint32_t producers, consumers, capacity;
    int closed;
    sub *subs;
    node *head[ROUTER_MAX_THREADS];
    uint32_t pending[ROUTER_MAX_THREADS][ROUTER_MAX_THREADS];
};

router_t *router_create(uint32_t producers, uint32_t consumers, uint32_t capacity) {
    if (!producers || producers > ROUTER_MAX_THREADS || !consumers ||
        consumers > ROUTER_MAX_THREADS || !capacity || capacity > ROUTER_MAX_CAPACITY)
        return NULL;
    router_t *r = calloc(1, sizeof *r);
    if (!r) return NULL;
    pthread_mutex_init(&r->lock, NULL);
    pthread_cond_init(&r->changed, NULL);
    r->producers = producers;
    r->consumers = consumers;
    r->capacity = capacity;
    return r;
}

void router_destroy(router_t *r) {
    if (!r) return;
    for (sub *s = r->subs; s;) {
        sub *next = s->next;
        free(s);
        s = next;
    }
    for (uint32_t c = 0; c < r->consumers; c++)
        for (node *n = r->head[c]; n;) {
            node *next = n->next;
            free(n);
            n = next;
        }
    pthread_cond_destroy(&r->changed);
    pthread_mutex_destroy(&r->lock);
    free(r);
}

static int valid(router_t *r, uint32_t consumer, const char *pattern) {
    size_t len = strnlen(pattern, ROUTER_MAX_TOPIC + 1);
    return consumer < r->consumers && len && len <= ROUTER_MAX_TOPIC;
}

int router_subscribe(router_t *r, uint32_t consumer, const char *pattern) {
    if (!valid(r, consumer, pattern)) return ROUTER_EINVAL;
    pthread_mutex_lock(&r->lock);
    for (sub *s = r->subs; s; s = s->next)
        if (s->consumer == consumer && !strcmp(s->pattern, pattern)) {
            pthread_mutex_unlock(&r->lock);
            return ROUTER_OK;
        }
    sub *s = calloc(1, sizeof *s);
    s->consumer = consumer;
    strcpy(s->pattern, pattern);
    s->next = r->subs;
    r->subs = s;
    pthread_mutex_unlock(&r->lock);
    return ROUTER_OK;
}

int router_unsubscribe(router_t *r, uint32_t consumer, const char *pattern) {
    if (!valid(r, consumer, pattern)) return ROUTER_EINVAL;
    int result = ROUTER_ENOENT;
    pthread_mutex_lock(&r->lock);
    for (sub **at = &r->subs; *at; at = &(*at)->next) {
        sub *s = *at;
        if (s->consumer == consumer && !strcmp(s->pattern, pattern)) {
            *at = s->next;
            free(s);
            result = ROUTER_OK;
            break;
        }
    }
    pthread_mutex_unlock(&r->lock);
    return result;
}

static int matches(const char *pattern, const char *topic) {
    if (!*pattern) return !*topic;
    if (*pattern == '*') return matches(pattern + 1, topic) || (*topic && matches(pattern, topic + 1));
    return *topic && (*pattern == '?' || *pattern == *topic) && matches(pattern + 1, topic + 1);
}

int router_publish(router_t *r, uint32_t producer, const char *topic, size_t topic_len,
                   const uint64_t data[2]) {
    if (producer >= r->producers || !topic_len || topic_len > ROUTER_MAX_TOPIC) return ROUTER_EINVAL;
    router_event event = {.data = {data[0], data[1]}, .producer = producer, .topic_len = topic_len};
    memcpy(event.topic, topic, topic_len);

    pthread_mutex_lock(&r->lock);
    if (r->closed) {
        pthread_mutex_unlock(&r->lock);
        return ROUTER_CLOSED;
    }
    int wanted[ROUTER_MAX_THREADS] = {0};
    for (sub *s = r->subs; s; s = s->next)
        if (matches(s->pattern, event.topic)) wanted[s->consumer] = 1;

    for (uint32_t c = 0; c < r->consumers; c++) {
        if (!wanted[c]) continue;
        while (r->pending[producer][c] == r->capacity && !r->closed)
            pthread_cond_wait(&r->changed, &r->lock);
        if (r->closed) {
            pthread_mutex_unlock(&r->lock);
            return ROUTER_CLOSED;
        }
        node *n = malloc(sizeof *n);
        n->event = event;
        n->next = NULL;
        node **end = &r->head[c];
        while (*end) end = &(*end)->next;
        *end = n;
        r->pending[producer][c]++;
        pthread_cond_broadcast(&r->changed);
    }
    pthread_mutex_unlock(&r->lock);
    return ROUTER_OK;
}

size_t router_recv(router_t *r, uint32_t consumer, router_event *out, size_t max) {
    if (consumer >= r->consumers || !max) return 0;
    pthread_mutex_lock(&r->lock);
    while (!r->head[consumer] && !r->closed) pthread_cond_wait(&r->changed, &r->lock);
    size_t count = 0;
    while (count < max && r->head[consumer]) {
        node *n = r->head[consumer];
        r->head[consumer] = n->next;
        r->pending[n->event.producer][consumer]--;
        out[count++] = n->event;
        free(n);
    }
    pthread_cond_broadcast(&r->changed);
    pthread_mutex_unlock(&r->lock);
    return count;
}

void router_close(router_t *r) {
    pthread_mutex_lock(&r->lock);
    r->closed = 1;
    pthread_cond_broadcast(&r->changed);
    pthread_mutex_unlock(&r->lock);
}
