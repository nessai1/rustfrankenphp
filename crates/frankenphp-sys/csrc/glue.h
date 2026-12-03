#ifndef _FRANKENPHP_RS_GLUE_H
#define _FRANKENPHP_RS_GLUE_H

#include "frankenphp.h"
#include <SAPI.h>
#include <Zend/zend_llist.h>
#include <stddef.h>
#include <stdint.h>

typedef void (*frankenphp_rs_header_cb)(void *user_data, const char *header,
                                        size_t header_len);

/* Fills the request-scoped fields of SG(request_info). The strings are
 * borrowed and must stay valid until the end of the request. */
void frankenphp_rs_set_request_info(sapi_request_info *info,
                                    const char *path_translated,
                                    const char *request_method,
                                    const char *query_string,
                                    int64_t content_length,
                                    const char *content_type,
                                    const char *request_uri, int proto_num);

void frankenphp_rs_set_path_translated(sapi_request_info *info,
                                       const char *path_translated);

/* Calls callback for each raw "Name: value" header of a sapi_headers list. */
void frankenphp_rs_each_header(zend_llist *headers,
                               frankenphp_rs_header_cb callback,
                               void *user_data);

const char *frankenphp_rs_zend_string_val(zend_string *s, size_t *len);

/* Value conversion between zval and the host. Type codes returned by
 * frankenphp_rs_zval_kind: */
#define FRANKENPHP_RS_NULL 0
#define FRANKENPHP_RS_FALSE 1
#define FRANKENPHP_RS_TRUE 2
#define FRANKENPHP_RS_LONG 3
#define FRANKENPHP_RS_DOUBLE 4
#define FRANKENPHP_RS_STRING 5
#define FRANKENPHP_RS_ARRAY 6
#define FRANKENPHP_RS_OTHER 7

int frankenphp_rs_zval_kind(zval *zv);
zend_long frankenphp_rs_zval_long(zval *zv);
double frankenphp_rs_zval_double(zval *zv);
const char *frankenphp_rs_zval_string(zval *zv, size_t *len);

typedef void (*frankenphp_rs_array_cb)(void *user_data, bool is_string_key,
                                       zend_long index, const char *key,
                                       size_t key_len, zval *value);

/* Iterates an array zval in order. Returns false if the array is already being
 * iterated (recursive array). */
bool frankenphp_rs_zval_array_each(zval *zv, frankenphp_rs_array_cb callback,
                                   void *user_data);

void frankenphp_rs_zval_set_null(zval *zv);
void frankenphp_rs_zval_set_bool(zval *zv, bool value);
void frankenphp_rs_zval_set_long(zval *zv, zend_long value);
void frankenphp_rs_zval_set_double(zval *zv, double value);
void frankenphp_rs_zval_set_string(zval *zv, const char *value, size_t len);
/* Turns zv into an empty array; entries are added with the functions below,
 * which return the zval to fill. */
void frankenphp_rs_zval_set_array(zval *zv, uint32_t size);
zval *frankenphp_rs_zval_array_add_index(zval *array, zend_long index);
zval *frankenphp_rs_zval_array_add_key(zval *array, const char *key,
                                       size_t key_len);

/* Request-scoped zend_string (released by PHP). */
zend_string *frankenphp_rs_new_string(const char *value, size_t len);

#endif
