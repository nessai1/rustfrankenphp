/*
 * Accessors for PHP engine structures used by the Rust host.
 *
 * Keeping field access in C means the Rust side never depends on the layout
 * of PHP structs, which changes between PHP versions and build options.
 */
#include "glue.h"

#include <SAPI.h>
#include <Zend/zend_llist.h>
#include <php.h>

void frankenphp_rs_set_request_info(sapi_request_info *info,
                                    const char *path_translated,
                                    const char *request_method,
                                    const char *query_string,
                                    int64_t content_length,
                                    const char *content_type,
                                    const char *request_uri, int proto_num) {
  info->path_translated = (char *)path_translated;
  info->request_method = request_method;
  info->query_string = (char *)query_string;
  info->content_length = (zend_long)content_length;
  info->content_type = content_type;
  info->request_uri = (char *)request_uri;
  info->proto_num = proto_num;
}

void frankenphp_rs_set_path_translated(sapi_request_info *info,
                                       const char *path_translated) {
  info->path_translated = (char *)path_translated;
}

void frankenphp_rs_each_header(zend_llist *headers,
                               frankenphp_rs_header_cb callback,
                               void *user_data) {
  zend_llist_element *current = headers->head;
  while (current != NULL) {
    sapi_header_struct *h = (sapi_header_struct *)current->data;
    callback(user_data, h->header, h->header_len);
    current = current->next;
  }
}

const char *frankenphp_rs_zend_string_val(zend_string *s, size_t *len) {
  *len = ZSTR_LEN(s);
  return ZSTR_VAL(s);
}

int frankenphp_rs_zval_kind(zval *zv) {
  ZVAL_DEREF(zv);
  switch (Z_TYPE_P(zv)) {
  case IS_UNDEF:
  case IS_NULL:
    return FRANKENPHP_RS_NULL;
  case IS_FALSE:
    return FRANKENPHP_RS_FALSE;
  case IS_TRUE:
    return FRANKENPHP_RS_TRUE;
  case IS_LONG:
    return FRANKENPHP_RS_LONG;
  case IS_DOUBLE:
    return FRANKENPHP_RS_DOUBLE;
  case IS_STRING:
    return FRANKENPHP_RS_STRING;
  case IS_ARRAY:
    return FRANKENPHP_RS_ARRAY;
  default:
    return FRANKENPHP_RS_OTHER;
  }
}

zend_long frankenphp_rs_zval_long(zval *zv) {
  ZVAL_DEREF(zv);
  return Z_LVAL_P(zv);
}

double frankenphp_rs_zval_double(zval *zv) {
  ZVAL_DEREF(zv);
  return Z_DVAL_P(zv);
}

const char *frankenphp_rs_zval_string(zval *zv, size_t *len) {
  ZVAL_DEREF(zv);
  *len = Z_STRLEN_P(zv);
  return Z_STRVAL_P(zv);
}

bool frankenphp_rs_zval_array_each(zval *zv, frankenphp_rs_array_cb callback,
                                   void *user_data) {
  ZVAL_DEREF(zv);
  HashTable *ht = Z_ARRVAL_P(zv);

  if (!(GC_FLAGS(ht) & GC_IMMUTABLE)) {
    if (GC_IS_RECURSIVE(ht)) {
      return false;
    }
    GC_PROTECT_RECURSION(ht);
  }

  zend_ulong index;
  zend_string *key;
  zval *value;
  ZEND_HASH_FOREACH_KEY_VAL(ht, index, key, value) {
    if (key != NULL) {
      callback(user_data, true, 0, ZSTR_VAL(key), ZSTR_LEN(key), value);
    } else {
      callback(user_data, false, (zend_long)index, NULL, 0, value);
    }
  }
  ZEND_HASH_FOREACH_END();

  if (!(GC_FLAGS(ht) & GC_IMMUTABLE)) {
    GC_UNPROTECT_RECURSION(ht);
  }

  return true;
}

void frankenphp_rs_zval_set_null(zval *zv) { ZVAL_NULL(zv); }

void frankenphp_rs_zval_set_bool(zval *zv, bool value) {
  ZVAL_BOOL(zv, value);
}

void frankenphp_rs_zval_set_long(zval *zv, zend_long value) {
  ZVAL_LONG(zv, value);
}

void frankenphp_rs_zval_set_double(zval *zv, double value) {
  ZVAL_DOUBLE(zv, value);
}

void frankenphp_rs_zval_set_string(zval *zv, const char *value, size_t len) {
  if (len == 0) {
    ZVAL_EMPTY_STRING(zv);
  } else {
    ZVAL_STRINGL(zv, value, len);
  }
}

void frankenphp_rs_zval_set_array(zval *zv, uint32_t size) {
  array_init_size(zv, size);
}

zval *frankenphp_rs_zval_array_add_index(zval *array, zend_long index) {
  zval tmp;
  ZVAL_NULL(&tmp);
  return zend_hash_index_update(Z_ARRVAL_P(array), (zend_ulong)index, &tmp);
}

zval *frankenphp_rs_zval_array_add_key(zval *array, const char *key,
                                       size_t key_len) {
  zval tmp;
  ZVAL_NULL(&tmp);
  return zend_symtable_str_update(Z_ARRVAL_P(array), key, key_len, &tmp);
}

zend_string *frankenphp_rs_new_string(const char *value, size_t len) {
  return zend_string_init(value, len, 0);
}
