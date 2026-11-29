/*
 * fuzzygram Telegram Mini App viewer — guarded Linux WebKitGTK 4.1 / GTK3 runtime.
 *
 * This is the NATIVE half of the Mini App runtime. The Rust side
 * (src/bin/telegram/mini_app_runtime.rs) spawns this binary, hands it the signed
 * launch URL exclusively on stdin (never argv, never logged, never persisted), and
 * kills it on account/auth cancellation. This process:
 *
 *   - reads the raw launch URL (one line) from stdin;
 *   - opens a separate GTK3 top-level window with a WebKit2GTK 4.1 view;
 *   - keeps the view to the STRICT expected origin and the MAIN frame only;
 *   - denies popups, downloads, permission requests and cross-origin navigation by
 *     default (no capability is silently granted just to complete a launch);
 *   - provides a Telegram bridge shim on the main frame only, and dispatches page->native
 *     actions (web_app_*) that are gated by an unguessable per-launch capability token;
 *   - after the launch URL line, keeps stdin open and honours `fzbridge:` lines (written
 *     by the Rust side) to inject native->page `receiveEvent`s without re-sending the URL;
 *   - applies Telegram chrome colours the page requests (header / background / bottom bar);
 *   - exits on window close, SIGTERM/SIGINT, web-process crash, or when a trusted
 *     `web_app_close` arrives.
 *
 * Policy mirror: the authoritative origin policy lives in Rust
 * (`mini_apps::WebAppUrl::permits_origin_of`). This C helper is a faithful mirror of
 * the *same* origin string (scheme://host[:port], default port normalized away); it is
 * kept intentionally tiny and display-free-testable via `--self-check`.
 *
 * # `--youtube` mode
 *
 * `--youtube` turns this into a single-purpose, separate-window inline YouTube player.
 * Instead of a launch URL, the host writes one JSON object `{"video_id":"<id>"}` on
 * stdin. The helper validates the id as exactly `[A-Za-z0-9_-]{11}`, loads a fixed
 * built-in HTML document (base URI `https://fuzzygram.app/`) that embeds
 * `https://www.youtube-nocookie.com/embed/<id>?autoplay=0&origin=https://fuzzygram.app`
 * through the official YouTube IFrame API, and speaks only typed JSON envelopes on
 * stdout: `{"type":...,"data":...}`. It denies any top-level navigation or new-window
 * request to a host outside the youtube allow-list and emits `open_external` so the
 * Rust host can offer the system browser. It fails closed on a malformed id (code 0).
 *
 * Exit codes:
 *   0  normal exit (window closed / terminated)
 *   1  bridge message-handler registration failed
 *   2  no launch URL / no valid youtube id on stdin
 *   3  no display / GTK init failed
 *   4  missing --origin
 *   5  --self-check FAILED
 *   6  OS randomness unavailable
 */

#include <gtk/gtk.h>
#include <webkit2/webkit2.h>
#include <json-glib/json-glib.h>

#include <signal.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/random.h>
#include <unistd.h>

static char *g_expected_origin = NULL;

/* An unguessable, per-launch capability token. A page<->native bridge message is only
 * honoured when it carries this exact token, so code in an untrusted iframe (which does
 * not run in the top frame's document scope and thus does not know the token) can never
 * close the viewer or trigger an expand. */
static char *g_cap = NULL;
/* The top-level window and web view, referenced by the bridge handlers. The handlers
 * need the window (to maximise/qu it) and the view (to prove the current origin). */
static GtkWidget *g_window = NULL;
static GtkWidget *g_web_view = NULL;
/* Native chrome the bridge paints: an optional header bar and bottom bar. They are only
 * created when a top-level window exists (never in --self-check). */
static GtkWidget *g_header_bar = NULL;
static GtkWidget *g_bottom_bar = NULL;
/* The most recently applied Telegram chrome colours, as normalized 0xRRGGBB; -1 means
 * "not set". Reported as `COLOR <name> 0xRRGGBB` lines to the host and read by
 * --self-check in its display-free form. */
static long g_bg_color = -1;
static long g_header_color = -1;
static long g_bottom_color = -1;
/* A single CSS provider driving the chrome bars' colours. It is created lazily in a
 * headed run (never in --self-check) and attached to the default screen at the
 * APPLICATION priority, so only this app's rules apply. */
static GtkCssProvider *g_css_provider = NULL;

/* `--youtube` mode selector and its one-shot emission guards. While this is set, the
 * window/title handlers emit `closed` (never the Mini App chrome), stdout carries only
 * typed JSON envelopes, and the youtube navigation allow-list replaces the origin gate. */
static int g_youtube_mode = 0;
static int g_youtube_ready_emitted = 0;
static int g_youtube_closed_emitted = 0;

/* ------------------------------------------------------------ youtube envelope out
 * In `--youtube` mode every line on stdout is exactly one typed JSON envelope
 * `{type, data(object|null)}` — never the Mini App READY/BRIDGE/CRASH lines — so the
 * Rust side can parse each record as JSON and nothing else. */
static void emit_type(const char *type) {
    printf("{\"type\":\"%s\",\"data\":null}\n", type);
    fflush(stdout);
}

static void emit_error(int code) {
    printf("{\"type\":\"error\",\"data\":{\"code\":%d}}\n", code);
    fflush(stdout);
}

/* JSON-encode a string as a quoted literal (for embedding a URL in an envelope). */
static char *json_quote(const char *s) {
    GString *g = g_string_new("\"");
    for (const unsigned char *p = (const unsigned char *)(s ? s : ""); *p; ++p) {
        unsigned char c = *p;
        switch (c) {
            case '"':  g_string_append(g, "\\\""); break;
            case '\\': g_string_append(g, "\\\\"); break;
            case '\n': g_string_append(g, "\\n"); break;
            case '\r': g_string_append(g, "\\r"); break;
            case '\t': g_string_append(g, "\\t"); break;
            case '\b': g_string_append(g, "\\b"); break;
            case '\f': g_string_append(g, "\\f"); break;
            default:
                if (c < 0x20) {
                    g_string_append_printf(g, "\\u%04x", c);
                } else {
                    g_string_append_c(g, (char)c);
                }
        }
    }
    g_string_append_c(g, '"');
    return g_string_free(g, FALSE);
}

static void emit_open_external(const char *url) {
    char *q = json_quote(url);
    printf("{\"type\":\"open_external\",\"data\":{\"url\":%s}}\n", q ? q : "\"\"");
    g_free(q);
    fflush(stdout);
}

static void youtube_emit_closed(void) {
    if (!g_youtube_closed_emitted) {
        g_youtube_closed_emitted = TRUE;
        emit_type("closed");
    }
}

/* Fail closed if the kernel cannot supply a fresh per-launch capability. */
static gboolean generate_cap(char out[33]) {
    static const char hex[] = "0123456789abcdef";
    unsigned char bytes[16];
    for (size_t have = 0; have < sizeof(bytes);) {
        ssize_t n = getrandom(bytes + have, sizeof(bytes) - have, 0);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return FALSE;
        have += (size_t)n;
    }
    for (size_t i = 0; i < sizeof(bytes); ++i) {
        out[i * 2] = hex[bytes[i] >> 4];
        out[i * 2 + 1] = hex[bytes[i] & 15];
    }
    out[32] = '\0';
    return TRUE;
}

/* Lower-case ASCII in place: scheme and host are case-insensitive and the url crate
 * normalizes them to lower case, so the mirror must too. */
static void ascii_to_lower(char *s) {
    for (char *p = s; *p; ++p) {
        if (*p >= 'A' && *p <= 'Z') {
            *p = (char)(*p - 'A' + 'a');
        }
    }
}

/* ---------------------------------------------------------------- origin math
 *
 * Compute the normalized origin "scheme://host[:port]" of an absolute URL. The default
 * port for a scheme is normalized away (https->443, http->80), and the scheme and host
 * are normalized to lower case, so "https://x.example:443/a" and "https://x.example/a"
 * yield the SAME origin, exactly as the Rust side (via the url crate) does.
 *
 * This is the single, robust origin parser used by every policy path. It FAILS CLOSED:
 * a URL containing a forbidden byte (control char, backslash) or embedded userinfo
 * (`user:pass@host`, which the Rust policy rejects as `UrlError::Credentials`), or with
 * a malformed/non-numeric port, is treated as unparseable and denied. Returns a
 * malloc'd string, or NULL. The caller frees the result.
 */
/* True if the URL contains a byte the url crate will not accept: a control character
 * (C0 or DEL) or a backslash. */
static int has_invalid_url_byte(const char *s) {
    for (const char *p = s; *p; ++p) {
        unsigned char c = (unsigned char)*p;
        if (c < 0x20 || c == 0x7f || c == '\\') {
            return 1;
        }
    }
    return 0;
}

static char *compute_origin(const char *uri) {
    if (!uri || !*uri) {
        return NULL;
    }
    if (has_invalid_url_byte(uri)) {
        return NULL; /* control char or backslash: unparseable */
    }
    const char *sep = strstr(uri, "://");
    if (!sep || sep == uri) {
        return NULL; /* no scheme, or empty scheme */
    }
    size_t scheme_len = (size_t)(sep - uri);
    char *scheme = malloc(scheme_len + 1);
    if (!scheme) {
        return NULL;
    }
    memcpy(scheme, uri, scheme_len);
    scheme[scheme_len] = '\0';
    /* Scheme is case-insensitive; normalize to lower case to match the url-crate
     * origin the Rust policy derives. */
    ascii_to_lower(scheme);

    const char *host_start = sep + 3;
    const char *p = host_start;
    while (*p && *p != '/' && *p != '?' && *p != '#') {
        p++;
    }
    size_t authority_len = (size_t)(p - host_start);
    if (authority_len == 0) {
        free(scheme);
        return NULL;
    }

    /* Forbid embedded userinfo: the Rust policy rejects credentials (UrlError::Credentials),
     * so an '@' anywhere in the authority makes the URL unparseable. */
    if (memchr(host_start, '@', authority_len)) {
        free(scheme);
        return NULL;
    }

    /* Detect an IPv6 literal "[...]" so a ':' inside brackets is not treated as port. */
    char *host = NULL;
    const char *port_str = NULL;
    size_t host_len = 0;
    if (*host_start == '[') {
        const char *close = strchr(host_start, ']');
        if (!close || (size_t)(close - host_start) >= authority_len) {
            free(scheme);
            return NULL;
        }
        host_len = (size_t)(close - (host_start + 1));
        host = malloc(host_len + 1);
        if (!host) {
            free(scheme);
            return NULL;
        }
        memcpy(host, host_start + 1, host_len);
        host[host_len] = '\0';
        const char *after = close + 1;
        if (*after == ':') {
            port_str = after + 1;
        }
    } else {
        const char *colon = memchr(host_start, ':', authority_len);
        if (colon) {
            host_len = (size_t)(colon - host_start);
            host = malloc(host_len + 1);
            if (!host) {
                free(scheme);
                return NULL;
            }
            memcpy(host, host_start, host_len);
            host[host_len] = '\0';
            port_str = colon + 1;
        } else {
            host_len = authority_len;
            host = malloc(host_len + 1);
            if (!host) {
                free(scheme);
                return NULL;
            }
            memcpy(host, host_start, host_len);
            host[host_len] = '\0';
        }
    }
    /* Host is case-insensitive; normalize to lower case to match the url-crate origin. */
    ascii_to_lower(host);
    if (!host[0]) {
        free(host);
        free(scheme);
        return NULL;
    }

    long port = -1;
    long default_port = -1;
    if (strcmp(scheme, "https") == 0) {
        default_port = 443;
    } else if (strcmp(scheme, "http") == 0) {
        default_port = 80;
    }
    if (port_str && *port_str) {
        /* A port, when present, must be a full numeric value in 1..65535; otherwise the
         * URL is malformed and we fail closed. It may be terminated by end-of-string or
         * a path/query/fragment delimiter. */
        char *end = NULL;
        long v = strtol(port_str, &end, 10);
        int delim = (*end == '\0' || *end == '/' || *end == '?' || *end == '#');
        if (end == port_str || !delim || v < 1 || v > 65535) {
            free(host);
            free(scheme);
            return NULL;
        }
        port = v;
    }

    size_t needed = scheme_len + 3 + host_len + 1; /* scheme://host + '\0' */
    char *port_part = NULL;
    if (port != -1 && port != default_port) {
        port_part = malloc(32);
        if (!port_part) {
            free(host);
            free(scheme);
            return NULL;
        }
        snprintf(port_part, 32, ":%ld", port);
        needed += strlen(port_part);
    }
    char *origin = malloc(needed);
    if (!origin) {
        free(port_part);
        free(host);
        free(scheme);
        return NULL;
    }
    snprintf(origin, needed, "%s://%s%s", scheme, host, port_part ? port_part : "");

    free(port_part);
    free(host);
    free(scheme);
    return origin;
}

/* True when `candidate_uri` (an absolute URL) has exactly the expected origin. Fails
 * closed: a missing/unparseable URL, or one with a different origin, is denied. */
static int origin_allows(const char *candidate_uri, const char *expected) {
    if (!candidate_uri || !*candidate_uri) {
        return 0; /* unknown target: deny */
    }
    char *o = compute_origin(candidate_uri);
    if (!o) {
        return 0; /* unparseable: deny (fail closed) */
    }
    int same = strcmp(o, expected) == 0;
    free(o);
    return same;
}

/* ------------------------------------------------------------------- policy */

/* Return the destination URI of a navigation action, or NULL if unavailable. */
static const char *navigation_destination(WebKitNavigationAction *action) {
    if (!action) {
        return NULL;
    }
    WebKitURIRequest *req = webkit_navigation_action_get_request(action);
    return req ? webkit_uri_request_get_uri(req) : NULL;
}

/* A frame name is not evidence of frame identity. Require the launch origin for
 * every navigation action; this deliberately excludes foreign iframe documents. */
static void decide_navigation(WebKitPolicyDecision *decision,
                              WebKitNavigationAction *action) {
    const char *dest = navigation_destination(action);
    /* Fail closed: an indeterminate destination is denied rather than "loaded". */
    if (!dest || !*dest) {
        webkit_policy_decision_ignore(decision);
        return;
    }
    if (origin_allows(dest, g_expected_origin)) {
        webkit_policy_decision_use(decision);
        return;
    }
    webkit_policy_decision_ignore(decision);
}

/* decide RESPONSE: the authoritative main-frame gate. Only the top-level document's
 * response is checked; subframe and subresource responses (images, css, iframe docs,
 * cross-origin CDN assets) are always allowed. A redirect or a foreign document that
 * results in a top-level response from a different origin is denied, so the view never
 * renders a working page on the wrong origin. */
static void decide_response(WebKitPolicyDecision *decision) {
    WebKitResponsePolicyDecision *resp_decision = WEBKIT_RESPONSE_POLICY_DECISION(decision);
    gboolean main_first = webkit_response_policy_decision_is_main_frame_main_resource(resp_decision);
    if (!main_first) {
        webkit_policy_decision_use(decision);
        return;
    }
    WebKitURIResponse *resp = webkit_response_policy_decision_get_response(resp_decision);
    const char *uri = resp ? webkit_uri_response_get_uri(resp) : NULL;
    if (origin_allows(uri, g_expected_origin)) {
        webkit_policy_decision_use(decision);
    } else {
        webkit_policy_decision_ignore(decision);
    }
}

/* decide-policy dispatcher: route each decision type to its handler. Navigation and
 * response decisions fail closed; new-window and unknown types never open a foreign
 * window or grant a capability. */
static gboolean on_decide_policy(WebKitWebView *wv, WebKitPolicyDecision *decision,
                                 WebKitPolicyDecisionType type, gpointer user_data) {
    (void)wv;
    (void)user_data;
    switch (type) {
        case WEBKIT_POLICY_DECISION_TYPE_NAVIGATION_ACTION: {
            WebKitNavigationPolicyDecision *nav = WEBKIT_NAVIGATION_POLICY_DECISION(decision);
            WebKitNavigationAction *action =
                nav ? webkit_navigation_policy_decision_get_navigation_action(nav) : NULL;
            decide_navigation(decision, action);
            return TRUE;
        }
        case WEBKIT_POLICY_DECISION_TYPE_RESPONSE:
            decide_response(decision);
            return TRUE;
        case WEBKIT_POLICY_DECISION_TYPE_NEW_WINDOW_ACTION:
            /* A target=_blank popup stays closed; the navigation is not followed. */
            webkit_policy_decision_ignore(decision);
            return TRUE;
        default:
            webkit_policy_decision_ignore(decision);
            return TRUE;
    }
}

/* deny every permission request (geolocation, camera, mic, notifications, ...). */
static gboolean on_file_chooser(WebKitWebView *wv, WebKitFileChooserRequest *req,
                                gpointer data) {
    (void)wv;
    (void)data;
    webkit_file_chooser_request_cancel(req);
    return TRUE;
}

/* Do not expose built-in copy-link, save, or open-in-new-window actions. */
static gboolean on_context_menu(WebKitWebView *wv, WebKitContextMenu *menu,
                                GdkEvent *event, WebKitHitTestResult *hit, gpointer data) {
    (void)wv;
    (void)menu;
    (void)event;
    (void)hit;
    (void)data;
    return TRUE;
}

static gboolean on_permission_request(WebKitWebView *wv, WebKitPermissionRequest *req,
                                      gpointer user_data) {
    (void)wv;
    (void)user_data;
    webkit_permission_request_deny(req);
    return TRUE;
}

/* deny downloads: never write bytes to disk by default. The signal lives on the
 * #WebKitWebContext, not the web view. */
static void on_download_started(WebKitWebContext *context, WebKitDownload *download,
                                gpointer user_data) {
    (void)context;
    (void)user_data;
    webkit_download_cancel(download);
}

/* deny popups: never create a sibling window for target=_blank. */
static GtkWidget *on_create(WebKitWebView *wv, WebKitNavigationAction *action,
                            gpointer user_data) {
    (void)wv;
    (void)action;
    (void)user_data;
    return NULL;
}

static void on_bridge_eval(GObject *source, GAsyncResult *res, gpointer user_data) {
    (void)user_data;
    WebKitWebView *wv = WEBKIT_WEB_VIEW(source);
    GError *err = NULL;
    JSCValue *val = webkit_web_view_evaluate_javascript_finish(wv, res, &err);
    if (!val) {
        puts("BRIDGE missing");
        g_clear_error(&err);
        return;
    }
    char *s = jsc_value_is_string(val) ? jsc_value_to_string(val) : NULL;
    printf("BRIDGE %s\n", s && strcmp(s, "present") == 0 ? "present" : "missing");
    if (s) {
        g_free(s);
    }
    g_object_unref(val);
}

static void on_load_changed(WebKitWebView *wv, WebKitLoadEvent event, gpointer user_data) {
    (void)user_data;
    if (event == WEBKIT_LOAD_FINISHED) {
        /* LOAD_FINISHED fires for the main frame load. Verify the actual origin we
         * landed on is exactly the expected one. If not, report a mismatch so the Rust
         * side refuses to present a "working" Mini App on the wrong origin. */
        const char *uri = webkit_web_view_get_uri(wv);
        char *landed = uri ? compute_origin(uri) : NULL;
        int ok = landed && strcmp(landed, g_expected_origin) == 0;
        printf("READY state=%s origin=%s\n", ok ? "ok" : "mismatch",
               ok ? g_expected_origin : "");
        fflush(stdout);
        free(landed);
        /* Confirm the injected Telegram bridge shim is present on the MAIN frame. */
        webkit_web_view_evaluate_javascript(
            wv,
            "(typeof window.TelegramWebviewProxy !== 'undefined' && "
            "window.TelegramWebviewProxy) ? 'present' : 'missing'",
            -1, NULL, NULL, NULL, on_bridge_eval, NULL);
    }
}

static gboolean on_delete_event(GtkWidget *widget, GdkEvent *event, gpointer user_data) {
    (void)widget;
    (void)event;
    (void)user_data;
    if (g_youtube_mode) {
        youtube_emit_closed();
    }
    gtk_main_quit();
    return TRUE;
}

static void on_destroy(GtkWidget *widget, gpointer user_data) {
    (void)widget;
    (void)user_data;
    if (g_youtube_mode) {
        youtube_emit_closed();
    }
    gtk_main_quit();
}

static void on_signal(int sig) {
    (void)sig;
    if (g_youtube_mode) {
        youtube_emit_closed();
    }
    gtk_main_quit();
}

static void on_web_process_terminated(WebKitWebView *wv, WebKitWebProcessTerminationReason reason,
                                      gpointer user_data) {
    (void)wv;
    (void)user_data;
    const char *r = "unknown";
    switch (reason) {
        case WEBKIT_WEB_PROCESS_CRASHED:
            r = "crashed";
            break;
        case WEBKIT_WEB_PROCESS_EXCEEDED_MEMORY_LIMIT:
            r = "memory-limit";
            break;
        default:
            r = "other";
            break;
    }
    if (g_youtube_mode) {
        /* In youtube mode stdout is JSON-only: emit a `closed` envelope, not a CRASH
         * line. The Rust side surfaces the fallback (browser) rather than a crash. */
        youtube_emit_closed();
    } else {
        printf("CRASH reason=%s\n", r);
    }
    fflush(stdout);
    gtk_main_quit();
}

/* ------------------------------------------------------------ telegram bridge
 *
 * A tiny, guarded shim on the MAIN frame only. The page's Mini App SDK calls
 * window.TelegramWebviewProxy.postEvent(type, data); we translate every supported
 * action into a script message to the native side. The native layer gates the message
 * by capability token AND top-level origin (see below), so an untrusted iframe (which
 * does not know the per-launch token) can never close the viewer, maximise the window,
 * or repaint the chrome.
 *
 * Wire format (bounded, fixed): "__tg__<cap>|<type>[|<json>]"
 *   - <cap>   the unguessable per-launch capability token;
 *   - <type>  the web_app_* action name;
 *   - <json>  JSON.stringify(data) when the SDK passed a non-null object, otherwise
 *             empty (the action is payload-free, e.g. web_app_close).
 *
 * The native side re-serialises a valid payload into a single typed envelope on stdout:
 * `EVENT {"type":"<name>","data":<object|null>}` — the payload is emitted verbatim when it
 * is valid JSON, and degrades to `"data":null` when it is absent or malformed. There is no
 * separate payload-free form: every event, including `web_app_ready`/`web_app_close`, is a
 * `{type, data}` envelope, so the Rust bridge fails closed on a missing payload the same
 * way for every action.
 */

/* The full set of page->native actions this launch recognises. Keep in lockstep with
 * `mini_app_bridge::MiniAppBridge` — anything not listed here is denied (fail closed),
 * and never reaches the Rust bridge. */
static int is_bridge_type(const char *type) {
    if (!type) return 0;
    static const char *const kTypes[] = {
        "web_app_back_button_pressed",
        "web_app_biometry_get_info",
        "web_app_close",
        "web_app_data_send",
        "web_app_exit_fullscreen",
        "web_app_expand",
        "web_app_invoke_custom_method",
        "web_app_open_invoice",
        "web_app_open_link",
        "web_app_open_popup",
        "web_app_open_tg_link",
        "web_app_read_text_from_clipboard",
        "web_app_ready",
        "web_app_request_fullscreen",
        "web_app_request_location",
        "web_app_request_phone",
        "web_app_request_theme",
        "web_app_request_viewport",
        "web_app_request_write_access",
        "web_app_set_background_color",
        "web_app_set_bottom_bar_color",
        "web_app_set_header_color",
        "web_app_setup_back_button",
        "web_app_setup_closing_behavior",
        "web_app_setup_main_button",
        "web_app_setup_secondary_button",
        "web_app_setup_settings_button",
        "web_app_setup_swipe_behavior",
        "web_app_switch_inline_query",
        "web_app_trigger_haptic_feedback",
    };
    for (size_t i = 0; i < sizeof(kTypes) / sizeof(kTypes[0]); ++i) {
        if (strcmp(type, kTypes[i]) == 0) {
            return 1;
        }
    }
    return 0;
}

/* Build the top-frame user script for a launch with `cap`. The caller frees it. It
 * installs the capability token and a minimal TelegramWebviewProxy whose postEvent
 * serialises the payload and forwards every call to the native message handler; the
 * native side filters by allow-list + token + origin. receiveEvent is a thin forwarder
 * into the page's SDK so `fzbridge:` injections reach the app. */
static char *bridge_script_new(const char *cap) {
    return g_strdup_printf(
        "(function () {"
        "  const cap = '%s';"
        "  var p = window.TelegramWebviewProxy;"
        "  if (!p) {"
        "    p = {"
        "      postEvent: function (type, data) {"
        "        let extra = '';"
        "        if (data !== null && data !== undefined) {"
        "          try { extra = '|' + JSON.stringify(data); } catch (e) {}"
        "        }"
        "        try { window.webkit.messageHandlers.tg.postMessage("
        "                  '__tg__' + cap + '|' + type + extra);"
        "        } catch (e) {}"
        "      },"
        "      receiveEvent: function (type, data) {"
        "        try {"
        "          if (window.Telegram && window.Telegram.WebView &&"
        "              window.Telegram.WebView.receiveEvent) {"
        "            window.Telegram.WebView.receiveEvent(type, data);"
        "          }"
        "        } catch (e) {}"
        "      }"
        "    };"
        "    window.TelegramWebviewProxy = p;"
        "  }"
        "})();"
        "window.Telegram = window.Telegram || {};",
        cap);
}

/* Parse a native-bound message into its capability token, action type, and optional
 * JSON payload. The wire format is "__tg__<cap>|<type>[|<json>]"; the payload is every
 * character after the SECOND '|', and is returned as a pointer into `msg` (never copied)
 * plus its length. Returns 0 when the framing is not exactly that, or a required field
 * is empty. */
static int parse_bridge_message(const char *msg, char *cap, size_t cap_sz,
                                char *type, size_t type_sz,
                                const char **payload, size_t *payload_len) {
    if (!msg || !type) {
        return 0;
    }
    if (strncmp(msg, "__tg__", 6) != 0) {
        return 0;
    }
    const char *p = msg + 6;
    const char *bar = strchr(p, '|');
    if (!bar) {
        return 0;
    }
    size_t cap_len = (size_t)(bar - p);
    if (cap_len == 0 || cap_len >= cap_sz) {
        return 0;
    }
    memcpy(cap, p, cap_len);
    cap[cap_len] = '\0';
    const char *type_start = bar + 1;
    const char *type_end = strchr(type_start, '|');
    size_t type_len = type_end ? (size_t)(type_end - type_start)
                               : strlen(type_start);
    if (type_len == 0 || type_len >= type_sz) {
        return 0;
    }
    memcpy(type, type_start, type_len);
    type[type_len] = '\0';
    if (payload) {
        *payload = NULL;
        *payload_len = 0;
        if (type_end) {
            const char *pay = type_end + 1;
            size_t n = strlen(pay);
            if (n > 0) {
                *payload = pay;
                *payload_len = n;
            }
        }
    }
    return 1;
}

/* True if `cap` is exactly the current per-launch capability token. */
static int bridge_cap_ok(const char *cap) {
    return g_cap && cap && strcmp(cap, g_cap) == 0;
}

/* Decide whether `msg` is a trusted, proven bridge action and, if so, copy its event
 * token into `type` (at most `type_sz` bytes) and return `type`; otherwise NULL.
 * `trusted` must already reflect whether the top-level document is on the expected
 * origin. Fail closed: a missing/malformed/unproven/unknown message is denied. */
static const char *bridge_decide(const char *msg, int trusted,
                                 char *cap, size_t cap_sz,
                                 char *type, size_t type_sz,
                                 const char **payload, size_t *payload_len) {
    if (!trusted || !type || type_sz == 0) {
        return NULL;
    }
    if (!parse_bridge_message(msg, cap, cap_sz, type, type_sz, payload, payload_len)) {
        return NULL;
    }
    if (!bridge_cap_ok(cap)) {
        return NULL;
    }
    if (!is_bridge_type(type)) {
        return NULL;
    }
    return type;
}

/* ---------------------------------------------------------------- colour parse */

/* Parse "#RRGGBB" (or "#RRGGBBAA", alpha ignored) into a normalized 0xRRGGBB long.
 * Returns FALSE for anything else (fail closed: the colour is simply not applied). */
static gboolean parse_hex_color(const char *s, long *out) {
    if (!s || !out) {
        return FALSE;
    }
    while (*s == ' ' || *s == '\t') {
        s++;
    }
    if (*s != '#') {
        return FALSE;
    }
    s++;
    size_t len = strlen(s);
    if (len != 6 && len != 8) {
        return FALSE;
    }
    for (size_t i = 0; i < len; ++i) {
        char c = s[i];
        if (!((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') ||
              (c >= 'A' && c <= 'F'))) {
            return FALSE;
        }
    }
    long v = strtol(s, NULL, 16);
    if (v < 0) {
        return FALSE;
    }
    if (len == 8) {
        /* #RRGGBBAA: drop the alpha byte, keep RRGGBB. */
        *out = (v >> 8) & 0xFFFFFFL;
    } else {
        *out = v & 0xFFFFFFL;
    }
    return TRUE;
}

static void rgba_from_rgb(long rgb, GdkRGBA *rgba) {
    rgba->red = (double)((rgb >> 16) & 0xFF) / 255.0;
    rgba->green = (double)((rgb >> 8) & 0xFF) / 255.0;
    rgba->blue = (double)(rgb & 0xFF) / 255.0;
    rgba->alpha = 1.0;
}

/* Reload the chrome-bar stylesheet from the two current bar colours. The colours were
 * already validated as #RRGGBB (0xRRGGBB) before this is called, so the CSS literal can
 * never be malformed and never lets an untrusted value inject CSS. A no-op when no
 * provider exists yet (i.e. --self-check). */
static void reload_chrome_css(void) {
    if (!g_css_provider) {
        return;
    }
    GString *css = g_string_new(NULL);
    if (g_header_color >= 0) {
        g_string_append_printf(css, "#fz-header-bar { background-color: #%06lx; }\n",
                               g_header_color);
    }
    if (g_bottom_color >= 0) {
        g_string_append_printf(css, "#fz-bottom-bar { background-color: #%06lx; }\n",
                               g_bottom_color);
    }
    GError *err = NULL;
    if (!gtk_css_provider_load_from_data(g_css_provider, css->str, (gssize)css->len, &err)) {
        g_clear_error(&err);
    }
    g_string_free(css, TRUE);
}

static void webview_set_bg(WebKitWebView *wv, long rgb) {
    GdkRGBA rgba;
    rgba_from_rgb(rgb, &rgba);
    webkit_web_view_set_background_color(wv, &rgba);
}

/* Apply a chrome colour event locally (only if a live window exists) and record it in a
 * global for the host to read; also reports `COLOR <type> 0xRRGGBB` on stdout. The
 * Rust bridge remains authoritative; this is a best-effort mirror for the display. */
static void apply_bridge_color(const char *type, const char *payload) {
    if (!type || !payload) {
        return;
    }
    long rgb;
    JsonParser *parser = json_parser_new();
    GError *err = NULL;
    if (!json_parser_load_from_data(parser, payload, -1, &err)) {
        g_clear_error(&err);
        g_object_unref(parser);
        return;
    }
    JsonNode *root = json_parser_get_root(parser);
    JsonObject *obj = root ? json_node_get_object(root) : NULL;
    if (!obj) {
        g_object_unref(parser);
        return;
    }
    const char *color = json_object_get_string_member_with_default(obj, "color", NULL);
    gboolean ok = color && parse_hex_color(color, &rgb);
    if (ok) {
        if (strcmp(type, "web_app_set_background_color") == 0) {
            g_bg_color = rgb;
            if (g_web_view) {
                webview_set_bg(WEBKIT_WEB_VIEW(g_web_view), rgb);
            }
        } else if (strcmp(type, "web_app_set_header_color") == 0) {
            g_header_color = rgb;
        } else if (strcmp(type, "web_app_set_bottom_bar_color") == 0) {
            g_bottom_color = rgb;
        }
        /* Rebuild the chrome stylesheet; the colour is already validated #RRGGBB. */
        reload_chrome_css();
        printf("COLOR %s 0x%06lx\n", type, rgb);
        fflush(stdout);
    }
    g_object_unref(parser);
}

/* --------------------------------------------------- native->page injection */

/* True if `s` (of length `len`) parses as valid JSON. Used to decide whether a payload
 * can be forwarded intact or must degrade to the fixed-token form. */
static gboolean payload_is_valid_json(const char *s, size_t len) {
    if (!s || len == 0) {
        return FALSE;
    }
    JsonParser *parser = json_parser_new();
    GError *err = NULL;
    gboolean ok = json_parser_load_from_data(parser, s, (gssize)len, &err);
    g_clear_error(&err);
    g_object_unref(parser);
    return ok;
}

/* Serialise a JsonNode to a newly-allocated JSON string, or NULL. Used to embed a
 * validated payload literal into the page. (json-glib 1.10's json_generator_to_gstring
 * asserts, but to_data is well-behaved for object/array/string/number/null roots.) */
static char *json_stringify_node(JsonNode *node) {
    if (!node) {
        return NULL;
    }
    JsonGenerator *gen = json_generator_new();
    json_generator_set_root(gen, node);
    gsize len = 0;
    gchar *s = json_generator_to_data(gen, &len);
    g_object_unref(gen);
    return s; /* g_malloc'd; caller frees with g_free */
}

/* Validate an `fzbridge:` stdin line (as written by the Rust runtime) into an event name
 * and a JSON data literal. Format: `fzbridge:{"event":"<name>","data":<json>}`. The
 * data JSON is a newly-allocated string (caller frees) and is always valid JSON (the
 * line is validated here). Returns FALSE for a malformed line or a missing/empty event
 * name (fail closed: nothing is injected). */
static gboolean parse_injection(const char *line, size_t len,
                                char *event, size_t event_sz,
                                const char **data_json, size_t *data_len) {
    if (!line || len == 0 || !event || event_sz == 0) {
        return FALSE;
    }
    if (strncmp(line, "fzbridge:", 9) != 0) {
        return FALSE;
    }
    const char *json_s = line + 9;
    size_t json_len = len - 9;
    JsonParser *parser = json_parser_new();
    GError *err = NULL;
    if (!json_parser_load_from_data(parser, json_s, (gssize)json_len, &err)) {
        g_clear_error(&err);
        g_object_unref(parser);
        return FALSE;
    }
    JsonNode *root = json_parser_get_root(parser);
    JsonObject *obj = root ? json_node_get_object(root) : NULL;
    if (!obj) {
        g_object_unref(parser);
        return FALSE;
    }
    const char *ev = json_object_get_string_member_with_default(obj, "event", NULL);
    if (!ev || !*ev) {
        g_object_unref(parser);
        return FALSE;
    }
    size_t ev_len = strlen(ev);
    if (ev_len == 0 || ev_len >= event_sz) {
        g_object_unref(parser);
        return FALSE;
    }
    memcpy(event, ev, ev_len);
    event[ev_len] = '\0';
    if (data_json) {
        *data_json = NULL;
        *data_len = 0;
        JsonNode *data = json_object_get_member(obj, "data");
        if (data) {
            char *s = json_stringify_node(data);
            if (s) {
                *data_json = s;
                *data_len = strlen(s);
            }
        }
    }
    g_object_unref(parser);
    return TRUE;
}

/* Inject a validated receiveEvent into the page. Only honoured when the top-level
 * document is provably on the expected origin (fail closed otherwise): native->page
 * events must never reach an unproven/foreign frame. */
static void inject_receive_event(const char *event, const char *data_json) {
    if (!g_web_view) {
        return;
    }
    const char *uri = webkit_web_view_get_uri(WEBKIT_WEB_VIEW(g_web_view));
    char *landed = uri ? compute_origin(uri) : NULL;
    int trusted = landed && strcmp(landed, g_expected_origin) == 0;
    free(landed);
    if (!trusted) {
        return;
    }
    const char *data = data_json ? data_json : "null";
    gchar *js = g_strdup_printf(
        "if (window.TelegramWebviewProxy && window.TelegramWebviewProxy.receiveEvent) {"
        "  try { window.TelegramWebviewProxy.receiveEvent(\"%s\", %s); } catch (e) {}"
        "}",
        event, data);
    webkit_web_view_evaluate_javascript(WEBKIT_WEB_VIEW(g_web_view), js, -1,
                                        NULL, NULL, NULL, NULL, NULL);
    g_free(js);
}

/* GLib stdin watch: after the one launch-URL line is consumed, every subsequent stdin
 * line is an `fzbridge:` native->page injection. A write from a dead child still results
 * in an EOF/HUP here, which simply stops the watch (never treats it as a crash). */
static gboolean on_stdin_line(GIOChannel *src, GIOCondition cond, gpointer user_data) {
    (void)user_data;
    if (cond & (G_IO_HUP | G_IO_ERR | G_IO_NVAL)) {
        return FALSE; /* child closed stdin: stop watching, don't fail the launch */
    }
    gsize len = 0;
    gchar *line = NULL;
    GError *err = NULL;
    GIOStatus st = g_io_channel_read_line(src, &line, &len, NULL, &err);
    if (st == G_IO_STATUS_EOF || st == G_IO_STATUS_ERROR) {
        g_clear_error(&err);
        g_free(line);
        return TRUE; /* keep watching until HUP/ERR is reported */
    }
    if (st == G_IO_STATUS_AGAIN || st == G_IO_STATUS_NORMAL) {
        if (line) {
            /* Trim trailing CR/LF before validating (we read raw bytes). */
            size_t trim = len;
            while (trim > 0 && (line[trim - 1] == '\n' || line[trim - 1] == '\r')) {
                trim--;
            }
            char event[64];
            const char *data = NULL;
            size_t data_len = 0;
            if (parse_injection(line, trim, event, sizeof(event), &data, &data_len)) {
                char *data_owned = (char *)data;
                inject_receive_event(event, data_owned);
                if (data_owned) {
                    g_free(data_owned);
                }
            }
            g_free(line);
        }
    }
    return TRUE;
}

/* The WebKit message-handler callback. `js_result` carries the string the page posted.
 * We only act when the capability matches AND the top-level document is on the
 * expected origin (never close/expand/repaint from an unproven/foreign frame). */
static void on_script_message(WebKitUserContentManager *manager,
                              WebKitJavascriptResult *js_result, gpointer user_data) {
    (void)manager;
    (void)user_data;
    JSCValue *val = webkit_javascript_result_get_js_value(js_result);
    char *msg = val ? jsc_value_to_string(val) : NULL;
    if (!msg) {
        return;
    }
    const char *uri = g_web_view ? webkit_web_view_get_uri(WEBKIT_WEB_VIEW(g_web_view)) : NULL;
    char *landed = uri ? compute_origin(uri) : NULL;
    int trusted = landed && strcmp(landed, g_expected_origin) == 0;
    free(landed);

    char cap[64];
    char type[64];
    const char *payload = NULL;
    size_t payload_len = 0;
    if (bridge_decide(msg, trusted, cap, sizeof(cap), type, sizeof(type),
                      &payload, &payload_len)) {
        int payload_ok = payload_is_valid_json(payload, payload_len);
        if (payload_ok) {
            printf("EVENT {\"type\":\"%s\",\"data\":%s}\n", type, payload);
        } else {
            /* One envelope for every event: an absent/malformed payload degrades to
             * `data:null` rather than a separate payload-free token form. */
            printf("EVENT {\"type\":\"%s\",\"data\":null}\n", type);
        }
        apply_bridge_color(type, payload);
        fflush(stdout);
        if (strcmp(type, "web_app_close") == 0) {
            gtk_main_quit();
        } else if (strcmp(type, "web_app_expand") == 0 && g_window) {
            gtk_window_maximize(GTK_WINDOW(g_window));
        }
        /* Every other action is forwarded and, where applicable, acknowledged via
         * the Rust-side bridge; nothing here needs to grant a capability. */
    }
    g_free(msg);
}

/* ------------------------------------------------------------ youtube policy
 * The `--youtube` mode is a single-purpose inline player, so the allow-list is NOT the
 * Mini App origin gate: it is the set of https hosts the player may ever navigate to /
 * open. Everything else is denied at the window boundary and reported so the Rust host
 * can offer the system browser. The Rust side (youtube_player.rs) mirrors this list
 * exactly for testing; keep them in lockstep.
 */

/* True when `s` is exactly 11 chars of `[A-Za-z0-9_-]` — the canonical YouTube video id
 * shape. Reused by both stdin parsing and the display-free self-check. */
static int youtube_id_valid(const char *s) {
    if (!s) {
        return 0;
    }
    size_t len = strlen(s);
    if (len != 11) {
        return 0;
    }
    for (size_t i = 0; i < len; ++i) {
        char c = s[i];
        if (!((c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') ||
              (c >= '0' && c <= '9') || c == '-' || c == '_')) {
            return 0;
        }
    }
    return 1;
}

/* Parse `{"video_id":"<id>"}` (tolerating surrounding whitespace) from the single stdin
 * line. The id must be exactly 11 chars and immediately closed by `"` then `}`. Returns
 * 0 for any other shape (fail closed: the player cannot be opened). */
static int youtube_parse_id(const char *line, char *out, size_t out_sz) {
    if (!line || !out || out_sz < 12) {
        return 0;
    }
    const char *p = line;
    while (*p == ' ' || *p == '\t') {
        p++;
    }
    if (strncmp(p, "{\"video_id\":\"", 13) != 0) {
        return 0;
    }
    p += 13;
    for (size_t i = 0; i < 11; ++i) {
        char c = p[i];
        if (c == '\0') {
            return 0;
        }
        out[i] = c;
    }
    out[11] = '\0';
    if (!youtube_id_valid(out)) {
        return 0;
    }
    if (p[11] != '"') {
        return 0;
    }
    const char *after = p + 12;
    while (*after == ' ' || *after == '\t') {
        after++;
    }
    return *after == '}';
}

/* True when `host` (length `host_len`, already lower-cased by compute_origin) is exactly
 * `allow` or a subdomain of it (x.allow). This is what lets www.youtube.com,
 * i.ytimg.com, redirector.googlevideo.com etc. resolve while still failing closed on
 * lookalikes (not-youtube.com, youtube.com.evil.test). */
static int host_matches_allow(const char *host, size_t host_len, const char *allow) {
    size_t al = strlen(allow);
    if (host_len == al) {
        return strncmp(host, allow, al) == 0;
    }
    if (host_len > al && host[host_len - al - 1] == '.' &&
        strncmp(host + host_len - al, allow, al) == 0) {
        return 1;
    }
    return 0;
}

static int is_allowed_youtube_host(const char *host, size_t host_len) {
    static const char *const kHosts[] = {
        "youtube-nocookie.com",
        "youtube.com",
        "ytimg.com",
        "googlevideo.com",
        "google.com",
        "gstatic.com",
        /* The viewer's own document origin: the initial `load_html` base. A navigation
         * to it (if any) must never be reported as an external request. */
        "fuzzygram.app",
    };
    for (size_t i = 0; i < sizeof(kHosts) / sizeof(kHosts[0]); ++i) {
        if (host_matches_allow(host, host_len, kHosts[i])) {
            return 1;
        }
    }
    return 0;
}

/* The navigation allow-list: `uri` must be an https absolute URL whose (lower-cased)
 * host is allowed. Fails closed for any other scheme/host/unparseable URL. The blank
 * initial document (`about:blank`) WebKit uses before a load is always allowed so the
 * first page is never reported as an external request. */
static int youtube_allow(const char *uri) {
    if (!uri || !*uri) {
        return 0;
    }
    if (strcmp(uri, "about:blank") == 0) {
        return 1;
    }
    char *origin = compute_origin(uri);
    if (!origin) {
        return 0;
    }
    int ok = 0;
    if (strncmp(origin, "https://", 8) == 0) {
        const char *host = origin + 8;
        size_t host_len = strcspn(host, ":");
        ok = is_allowed_youtube_host(host, host_len);
    }
    free(origin);
    return ok;
}

/* The fixed built-in HTML for a video. The page has no network origin of its own; it is
 * loaded with base URI https://fuzzygram.app/, and the IFrame API is instructed to send
 * its postMessage traffic to that same `origin` (the required client identity). The
 * DOM is minimal: no toolbar, no overlay, no controls — only the YouTube player. */
static char *youtube_html_new(const char *id) {
    return g_strdup_printf(
        "<!DOCTYPE html>"
        "<html><head><meta charset=\"utf-8\">"
        "<style>html,body{margin:0;padding:0;width:100%%;height:100%%;background:#000;}"
        "#player{position:absolute;inset:0;}</style>"
        "</head><body><div id=\"player\"></div>"
        "<script>"
        "(function(){"
        "var post=function(m){try{window.webkit.messageHandlers.fzyoutube.postMessage(m);}catch(e){}};"
        "var tag=document.createElement('script');"
        "tag.src='https://www.youtube.com/iframe_api';"
        "var s=document.getElementsByTagName('script')[0];"
        "s.parentNode.insertBefore(tag,s);"
        "window.onYouTubeIframeAPIReady=function(){"
        "new YT.Player('player',{"
        "videoId:'%s',"
        "playerVars:{autoplay:0,origin:'https://fuzzygram.app'},"
        "events:{onError:function(e){post('error:'+e.data);}}"
        "});};"
        "})();"
        "</script></body></html>",
        id);
}

/* The page->native channel for the player. The injected HTML posts `error:<code>` when
 * the IFrame API reports a player error; the native side maps 101/150/2/5/100 to a Rust
 * fallback (embedding disabled / video unavailable) and relays every other code as a
 * plain error. No other event is needed: readiness is signalled by load-changed. */
static void on_youtube_script_message(WebKitUserContentManager *manager,
                                      WebKitJavascriptResult *js_result, gpointer user_data) {
    (void)manager;
    (void)user_data;
    JSCValue *val = webkit_javascript_result_get_js_value(js_result);
    char *msg = val ? jsc_value_to_string(val) : NULL;
    if (!msg) {
        return;
    }
    if (strncmp(msg, "error:", 6) == 0) {
        emit_error(atoi(msg + 6));
    }
    g_free(msg);
}

static void on_youtube_load_changed(WebKitWebView *wv, WebKitLoadEvent event, gpointer user_data) {
    (void)wv;
    (void)user_data;
    if (event == WEBKIT_LOAD_FINISHED && !g_youtube_ready_emitted) {
        g_youtube_ready_emitted = TRUE;
        emit_type("ready");
    }
}

/* The youtube decide-policy gate. Top-level navigation to an allowed host is followed;
 * anything else (disallowed host, or a redirect that lands outside the list) is denied
 * at the window boundary and reported as `open_external`. New-window requests never
 * spawn a sibling window; the target is always reported as `open_external`. Subframe
 * and subresource responses are always allowed so the player and its assets load. */
static gboolean on_youtube_decide_policy(WebKitWebView *wv, WebKitPolicyDecision *decision,
                                        WebKitPolicyDecisionType type, gpointer user_data) {
    (void)wv;
    (void)user_data;
    switch (type) {
        case WEBKIT_POLICY_DECISION_TYPE_NAVIGATION_ACTION: {
            WebKitNavigationPolicyDecision *nav = WEBKIT_NAVIGATION_POLICY_DECISION(decision);
            WebKitNavigationAction *action =
                nav ? webkit_navigation_policy_decision_get_navigation_action(nav) : NULL;
            const char *dest = navigation_destination(action);
            if (dest && youtube_allow(dest)) {
                webkit_policy_decision_use(decision);
            } else {
                if (dest) {
                    emit_open_external(dest);
                }
                webkit_policy_decision_ignore(decision);
            }
            return TRUE;
        }
        case WEBKIT_POLICY_DECISION_TYPE_RESPONSE: {
            WebKitResponsePolicyDecision *rd = WEBKIT_RESPONSE_POLICY_DECISION(decision);
            if (webkit_response_policy_decision_is_main_frame_main_resource(rd)) {
                WebKitURIResponse *resp = webkit_response_policy_decision_get_response(rd);
                const char *uri = resp ? webkit_uri_response_get_uri(resp) : NULL;
                if (!uri || !*uri || youtube_allow(uri)) {
                    webkit_policy_decision_use(decision);
                } else {
                    emit_open_external(uri);
                    webkit_policy_decision_ignore(decision);
                }
            } else {
                webkit_policy_decision_use(decision);
            }
            return TRUE;
        }
        case WEBKIT_POLICY_DECISION_TYPE_NEW_WINDOW_ACTION: {
            WebKitNavigationPolicyDecision *nav = WEBKIT_NAVIGATION_POLICY_DECISION(decision);
            WebKitNavigationAction *action =
                nav ? webkit_navigation_policy_decision_get_navigation_action(nav) : NULL;
            const char *url = navigation_destination(action);
            if (url) {
                emit_open_external(url);
            }
            webkit_policy_decision_ignore(decision);
            return TRUE;
        }
        default:
            webkit_policy_decision_ignore(decision);
            return TRUE;
    }
}

/* ------------------------------------------------------------------ self-check
 * Display-free verification of the origin mirror, the bridge gate, colour parsing and
 * the injection parser. Run as `--self-check`; prints a single PASS/FAIL line and exits
 * 0 or 5. No display, no network, no window.
 */
static int run_self_check(void) {
    const char *expected = "https://bot.example";
    struct {
        const char *candidate;
        int expect;
    } cases[] = {
        /* Same-origin accepted (including default-port and case normalization). */
        {"https://bot.example/app", 1},
        {"https://bot.example:443/app?sig=0#init", 1},
        {"https://BOT.example", 1},                     /* host is case-insensitive */
        {"https://bot.example:8443/app", 0},            /* non-default port differs */
        {"http://bot.example/app", 0},                  /* scheme differs */
        {"https://other.example/app", 0},               /* host differs */
        {"https://sub.bot.example/app", 0},             /* different host */
        {"https://[::1]/x", 0},                         /* IPv6 different host */
        /* Fail closed: embedded userinfo is forbidden. */
        {"https://user:pass@bot.example/app", 0},
        {"https://user@bot.example/app", 0},
        /* Fail closed: control characters and backslash. */
        {"https://bot.example/app\n", 0},
        {"https://bot.example/app\t", 0},
        {"https://bot.example/app\x01", 0},
        {"https://bot.example/a\\b", 0},
        /* Fail closed: malformed / missing port. */
        {"https://bot.example:abc/x", 0},
        {"https://bot.example:0/x", 0},
        {"https://bot.example:70000/x", 0},
        /* Fail closed: unparseable / empty. */
        {"", 0},
        {"notaurl", 0},
        {"https://", 0},
        {"https:///path", 0},
        {"//host/path", 0},
        {NULL, 0},
    };
    int failed = 0;
    for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); ++i) {
        int got = origin_allows(cases[i].candidate, expected);
        if (got != cases[i].expect) {
            fprintf(stderr, "self-check case %zu: candidate=%s expect=%d got=%d\n",
                    i, cases[i].candidate ? cases[i].candidate : "(null)", cases[i].expect, got);
            failed = 1;
        }
    }
    /* The expected origin itself must normalize to itself (idempotent). */
    {
        char *a = compute_origin(expected);
        int bad = !a || strcmp(a, expected) != 0;
        free(a);
        if (bad) {
            fprintf(stderr, "self-check: expected origin did not round-trip\n");
            failed = 1;
        }
    }

    /* ---- colour parse ---- */
    {
        struct {
            const char *hex;
            long expect;
            int ok;
        } color_case[] = {
            {"#112233", 0x112233L, 1},
            {"#aAbBcC", 0xAABBCCL, 1},
            {"#11223344", 0x112233L, 1},   /* alpha ignored */
            {"#12345", 0, 0},
            {"#1234567", 0, 0},
            {"#12ZZ34", 0, 0},
            {"112233", 0, 0},              /* missing '#': invalid for Telegram */
            {"", 0, 0},
            {"#", 0, 0},
            {NULL, 0, 0},
        };
        for (size_t i = 0; i < sizeof(color_case) / sizeof(color_case[0]); ++i) {
            long got = -1;
            int ok = parse_hex_color(color_case[i].hex, &got);
            if (ok != color_case[i].ok || (ok && got != color_case[i].expect)) {
                fprintf(stderr,
                        "self-check colour %zu: hex=%s expect ok=%d val=0x%06lx got ok=%d val=0x%06lx\n",
                        i, color_case[i].hex ? color_case[i].hex : "(null)",
                        color_case[i].ok, color_case[i].expect, ok, got);
                failed = 1;
            }
        }
    }

    /* ---- bridge message validation (fail-closed) ----
     * Set a known capability token and prove that only a well-formed message carrying
     * that exact token is accepted; a wrong token, a missing token, an unknown action,
     * malformed framing, an unproven origin, and a payload are all gated. */
    g_cap = "deadbeefcafe";
    {
        struct {
            const char *msg;
            int trusted;
            const char *expect_type; /* non-NULL means a specific accepted event */
        } bridge_case[] = {
            /* Accepted: exact token, supported actions (with and without payload). */
            {"__tg__deadbeefcafe|web_app_close", 1, "web_app_close"},
            {"__tg__deadbeefcafe|web_app_expand", 1, "web_app_expand"},
            {"__tg__deadbeefcafe|web_app_ready", 1, "web_app_ready"},
            {"__tg__deadbeefcafe|web_app_setup_main_button", 1, "web_app_setup_main_button"},
            {"__tg__deadbeefcafe|web_app_set_header_color|{\"color\":\"#112233\"}", 1,
             "web_app_set_header_color"},
            {"__tg__deadbeefcafe|web_app_open_link|{\"url\":\"https://x.example\"}", 1,
             "web_app_open_link"},
            /* The longest allow-listed name must fit the holder buffer (32 chars + NUL). */
            {"__tg__deadbeefcafe|web_app_read_text_from_clipboard|{\"ok\":true}", 1,
             "web_app_read_text_from_clipboard"},
            /* Provenance unproven: ignore even a well-formed trusted message. */
            {"__tg__deadbeefcafe|web_app_close", 0, NULL},
            /* Wrong / missing capability: the untrusted iframe case -> ignored. */
            {"__tg__bogus|web_app_close", 1, NULL},
            {"__tg__|web_app_close", 1, NULL},
            /* Prefix / framing errors. */
            {"deadbeefcafe|web_app_close", 1, NULL},
            {"__tg__deadbeefcafe", 1, NULL},
            {"__tg__deadbeefcafe|", 1, NULL},
            {"", 1, NULL},
            {NULL, 1, NULL},
            /* Unknown action: ignored (not in the allow-list). */
            {"__tg__deadbeefcafe|web_app_theme_changed", 1, NULL},
            {"__tg__deadbeefcafe|web_app_bogus", 1, NULL},
        };
        char capbuf[64];
        char typebuf[64];
        for (size_t i = 0; i < sizeof(bridge_case) / sizeof(bridge_case[0]); ++i) {
            const char *payload = NULL;
            size_t payload_len = 0;
            const char *got = bridge_decide(bridge_case[i].msg, bridge_case[i].trusted,
                                            capbuf, sizeof(capbuf),
                                            typebuf, sizeof(typebuf),
                                            &payload, &payload_len);
            int ok = (got == NULL && bridge_case[i].expect_type == NULL) ||
                     (got != NULL && bridge_case[i].expect_type &&
                      strcmp(got, bridge_case[i].expect_type) == 0);
            if (!ok) {
                fprintf(stderr,
                        "self-check bridge case %zu: msg=%s trusted=%d expect=%s got=%s\n",
                        i, bridge_case[i].msg ? bridge_case[i].msg : "(null)",
                        bridge_case[i].trusted,
                        bridge_case[i].expect_type ? bridge_case[i].expect_type : "(null)",
                        got ? got : "(null)");
                failed = 1;
            }
        }
    }
    g_cap = NULL;

    /* ---- injection parser (fail-closed) ----
     * Only a well-formed `fzbridge:{"event":...}` line with a non-empty event name is
     * accepted; malformed JSON, a missing event, and foreign prefixes are denied. */
    {
        struct {
            const char *line;
            int ok;
            const char *expect_event;
        } inject_case[] = {
            {"fzbridge:{\"event\":\"theme_changed\",\"data\":{\"a\":1}}", 1, "theme_changed"},
            {"fzbridge:{\"event\":\"back_button_pressed\",\"data\":null}", 1, "back_button_pressed"},
            {"fzbridge:{\"event\":\"close\"}", 1, "close"},
            {"fzbridge:{\"event\":\"\",\"data\":null}", 0, NULL},
            {"fzbridge:{not-json}", 0, NULL},
            {"fzbridge:{}", 0, NULL},
            {"something-else", 0, NULL},
            {"", 0, NULL},
            {NULL, 0, NULL},
        };
        for (size_t i = 0; i < sizeof(inject_case) / sizeof(inject_case[0]); ++i) {
            char event[64];
            const char *data = NULL;
            size_t data_len = 0;
            const char *line = inject_case[i].line;
            size_t len = line ? strlen(line) : 0;
            int ok = parse_injection(line, len, event, sizeof(event), &data, &data_len);
            int event_ok = ok && inject_case[i].expect_event &&
                           strcmp(event, inject_case[i].expect_event) == 0;
            if (ok != inject_case[i].ok || (event_ok != inject_case[i].ok)) {
                fprintf(stderr,
                        "self-check inject %zu: line=%s expect ok=%d event=%s got ok=%d event=%s\n",
                        i, line ? line : "(null)", inject_case[i].ok,
                        inject_case[i].expect_event ? inject_case[i].expect_event : "(null)",
                        ok, event_ok ? event : "(none)");
                failed = 1;
            }
            if (data) {
                g_free((char *)data);
            }
        }
    }

    /* ---- colour application (display-free) ----
     * apply_bridge_color must only ever store a validated #RRGGBB; an invalid colour or
     * malformed payload must never overwrite a previously applied chrome colour. */
    {
        g_bg_color = g_header_color = g_bottom_color = -1;
        apply_bridge_color("web_app_set_background_color", "{\"color\":\"#112233\"}");
        apply_bridge_color("web_app_set_header_color", "{\"color\":\"#aabbcc\"}");
        apply_bridge_color("web_app_set_bottom_bar_color", "{\"color\":\"#123456\"}");
        if (g_bg_color != 0x112233L || g_header_color != 0xAABBCCL ||
            g_bottom_color != 0x123456L) {
            fprintf(stderr, "self-check: chrome colours not applied\n");
            failed = 1;
        }
        /* A missing '#' (invalid) must be ignored, keeping the previous value. */
        apply_bridge_color("web_app_set_background_color", "{\"color\":\"112233\"}");
        if (g_bg_color != 0x112233L) {
            fprintf(stderr, "self-check: invalid colour overwrote background\n");
            failed = 1;
        }
        /* Malformed JSON must be ignored entirely. */
        apply_bridge_color("web_app_set_header_color", "{not-json");
        if (g_header_color != 0xAABBCCL) {
            fprintf(stderr, "self-check: malformed payload overwrote header\n");
            failed = 1;
        }
    }

    /* ---- youtube id validation (fail-closed) ----
     * The player only ever accepts an exactly-11-char `[A-Za-z0-9_-]` id. Anything else
     * is rejected so a malformed stdin record never opens a blank/broken window. */
    {
        struct {
            const char *s;
            int expect;
        } id_case[] = {
            {"abcDEF012-_", 1},
            {"0123456789a", 1},
            {"ABCDEFGHIJK", 1},
            {"-_-_-_-_-_-", 1},
            {"12345678910", 1},
            /* Rejected: wrong length, forbidden char, empty. */
            {"short", 0},
            {"123456789012", 0},
            {"abcDEF012!", 0},
            {"abcDEF012", 0},
            {"abcDEF012-_-", 0},
            {"", 0},
            {NULL, 0},
        };
        for (size_t i = 0; i < sizeof(id_case) / sizeof(id_case[0]); ++i) {
            int got = youtube_id_valid(id_case[i].s);
            if (got != id_case[i].expect) {
                fprintf(stderr,
                        "self-check youtube id %zu: id=%s expect=%d got=%d\n",
                        i, id_case[i].s ? id_case[i].s : "(null)", id_case[i].expect, got);
                failed = 1;
            }
        }
    }

    /* ---- youtube navigation allow-list (fail-closed) ----
     * Only https URLs whose (normalized, lower-cased) host is in the player allow-list
     * may navigate/open. Everything else is denied and reported as `open_external`. */
    {
        struct {
            const char *uri;
            int expect;
        } nav_case[] = {
            /* Allowed: https hosts in the list, subdomains and host-case normalized. */
            {"https://www.youtube-nocookie.com/embed/abcDEF012-_?autoplay=0", 1},
            {"https://www.youtube.com/iframe_api", 1},
            {"https://youtube.com/embed/x", 1},
            {"https://i.ytimg.com/vi/abc/0.jpg", 1},
            {"https://redirector.googlevideo.com/videoplayback?x=1", 1},
            {"https://www.google.com/", 1},
            {"https://www.gstatic.com/x", 1},
            {"https://WWW.YOUTUBE.COM/x", 1},           /* host case-insensitive */
            {"https://youtube.com:443/x", 1},            /* default port dropped */
            {"https://www.youtube.com:8443/x", 1},       /* non-default https port, same host */
            {"https://fuzzygram.app/", 1},               /* the player's own document origin */
            {"about:blank", 1},                          /* initial blank document is always allowed */
            /* Denied: wrong scheme, lookalike host, userinfo, IPv6, unparseable. */
            {"http://www.youtube.com/", 0},
            {"https://evil.example/x", 0},
            {"https://not-youtube.com/x", 0},
            {"https://www.youtube.com.evil.test/x", 0},
            {"https://youtube.com@evil.test/x", 0},
            {"https://evil.test@youtube.com/x", 0},
            {"https://[::1]/x", 0},
            {"", 0},
            {NULL, 0},
        };
        for (size_t i = 0; i < sizeof(nav_case) / sizeof(nav_case[0]); ++i) {
            int got = youtube_allow(nav_case[i].uri);
            if (got != nav_case[i].expect) {
                fprintf(stderr,
                        "self-check youtube nav %zu: uri=%s expect=%d got=%d\n",
                        i, nav_case[i].uri ? nav_case[i].uri : "(null)", nav_case[i].expect, got);
                failed = 1;
            }
        }
    }

    printf("SELF-CHECK %s\n", failed ? "FAIL" : "PASS");
    return failed ? 5 : 0;
}

/* ------------------------------------------------------------ youtube main mode
 * The `--youtube` entry point. It reads one `{"video_id":"<id>"}` line on stdin,
 * validates the id, opens a separate ephemeral WebKit window with the fixed embed HTML
 * and emits the youtube lifecycle envelopes. No Mini App bridge script, chrome bars or
 * `fzbridge:` stdin watch are set up: the player is a plain single-purpose surface.
 */
static int run_youtube_mode(int argc, char **argv) {
    static char line[64];
    if (!fgets(line, sizeof(line), stdin)) {
        emit_error(0);
        return 2;
    }
    line[strcspn(line, "\r\n")] = '\0';

    char id[12];
    if (!youtube_parse_id(line, id, sizeof(id))) {
        emit_error(0);
        return 2;
    }

    if (!gtk_init_check(&argc, &argv)) {
        emit_error(3);
        return 3;
    }

    GtkWidget *window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    gtk_window_set_title(GTK_WINDOW(window), "YouTube");
    gtk_window_set_default_size(GTK_WINDOW(window), 480, 360);

    /* Fresh, fully ephemeral WebKit context: no persistent player data, just like the
     * Mini App viewer. */
    WebKitWebContext *ctx = webkit_web_context_new_ephemeral();
    GtkWidget *wv = webkit_web_view_new_with_context(ctx);
    g_object_unref(ctx); /* the web view holds its own reference */

    gtk_container_add(GTK_CONTAINER(window), wv);

    /* Expose the globals the player handlers need (window/view for close/quit). */
    g_window = window;
    g_web_view = wv;

    /* The player's page->native channel: the injected HTML posts `error:<code>` when the
     * IFrame API reports a player error. Connect before registering (avoid a race). */
    WebKitUserContentManager *ucm = webkit_web_view_get_user_content_manager(WEBKIT_WEB_VIEW(wv));
    g_signal_connect(ucm, "script-message-received::fzyoutube",
                     G_CALLBACK(on_youtube_script_message), NULL);
    if (!webkit_user_content_manager_register_script_message_handler(ucm, "fzyoutube")) {
        fprintf(stderr, "could not register youtube bridge handler\n");
        return 1;
    }

    WebKitWebContext *live_ctx = webkit_web_view_get_context(WEBKIT_WEB_VIEW(wv));
    g_signal_connect(wv, "decide-policy", G_CALLBACK(on_youtube_decide_policy), NULL);
    g_signal_connect(wv, "permission-request", G_CALLBACK(on_permission_request), NULL);
    g_signal_connect(wv, "run-file-chooser", G_CALLBACK(on_file_chooser), NULL);
    g_signal_connect(wv, "context-menu", G_CALLBACK(on_context_menu), NULL);
    g_signal_connect(live_ctx, "download-started", G_CALLBACK(on_download_started), NULL);
    g_signal_connect(wv, "create", G_CALLBACK(on_create), NULL);
    g_signal_connect(wv, "load-changed", G_CALLBACK(on_youtube_load_changed), NULL);
    g_signal_connect(wv, "web-process-terminated", G_CALLBACK(on_web_process_terminated), NULL);
    g_signal_connect(window, "delete-event", G_CALLBACK(on_delete_event), NULL);
    g_signal_connect(window, "destroy", G_CALLBACK(on_destroy), NULL);

    signal(SIGTERM, on_signal);
    signal(SIGINT, on_signal);

    /* Same quiet consumer surface as the Mini App view; no devtools/console spam. */
    WebKitSettings *settings = webkit_web_view_get_settings(WEBKIT_WEB_VIEW(wv));
    g_object_set(settings,
                 "enable-javascript", TRUE,
                 "enable-smooth-scrolling", TRUE,
                 "enable-developer-extras", FALSE,
                 "enable-write-console-messages-to-stdout", FALSE,
                 "javascript-can-access-clipboard", FALSE,
                 "enable-fullscreen", TRUE,
                 "enable-webrtc", FALSE,
                 "enable-media-stream", FALSE, NULL);

    gtk_widget_show_all(window);

    char *html = youtube_html_new(id);
    webkit_web_view_load_html(WEBKIT_WEB_VIEW(wv), html, "https://fuzzygram.app/");
    g_free(html);

    gtk_main();
    return 0;
}

/* -------------------------------------------------------------------- main */
int main(int argc, char **argv) {
    gboolean self_check = FALSE;
    gboolean youtube_mode = FALSE;
    for (int i = 1; i < argc; ++i) {
        if (strcmp(argv[i], "--origin") == 0 && i + 1 < argc) {
            g_expected_origin = argv[++i];
        } else if (strcmp(argv[i], "--self-check") == 0) {
            self_check = TRUE;
        } else if (strcmp(argv[i], "--youtube") == 0) {
            youtube_mode = TRUE;
        }
    }
    if (self_check) {
        return run_self_check();
    }
    if (youtube_mode) {
        g_youtube_mode = TRUE;
        return run_youtube_mode(argc, argv);
    }
    if (!g_expected_origin) {
        fprintf(stderr, "missing --origin\n");
        return 4;
    }

    /* Read the single launch URL line from stdin. A signed Mini App launch URL can
     * carry a sizable init-data payload, so allow up to 1 MiB. */
    static char url[1024 * 1024];
    if (!fgets(url, sizeof(url), stdin) || url[0] == '\0') {
        fprintf(stderr, "no launch URL on stdin\n");
        return 2;
    }
    url[strcspn(url, "\r\n")] = '\0';

    if (!gtk_init_check(&argc, &argv)) {
        g_print("ERR no display\n");
        return 3;
    }

    GtkWidget *window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    gtk_window_set_title(GTK_WINDOW(window), "Telegram Mini App");
    gtk_window_set_default_size(GTK_WINDOW(window), 420, 640);

    /* A native chrome shell: an optional header bar (top) and bottom bar. The bridge
     * paints the header/background/bottom-bar colours the page requests onto these. */
    GtkWidget *header_bar = gtk_header_bar_new();
    gtk_header_bar_set_show_close_button(GTK_HEADER_BAR(header_bar), TRUE);
    gtk_header_bar_set_title(GTK_HEADER_BAR(header_bar), "Telegram Mini App");
    gtk_window_set_titlebar(GTK_WINDOW(window), header_bar);

    GtkWidget *vbox = gtk_box_new(GTK_ORIENTATION_VERTICAL, 0);
    gtk_container_add(GTK_CONTAINER(window), vbox);

    /* Fresh, fully ephemeral WebKit context: no persistent website data (cookies,
     * localStorage, cache) is written or read across launches. */
    WebKitWebContext *ctx = webkit_web_context_new_ephemeral();
    GtkWidget *wv = webkit_web_view_new_with_context(ctx);
    g_object_unref(ctx); /* the web view holds its own reference */

    gtk_box_pack_start(GTK_BOX(vbox), wv, TRUE, TRUE, 0);

    /* A thin, bottom chrome bar that the bridge can colour. No buttons are added here:
     * the host (egui/session) renders the menu/settings/back actions in the Rust chrome. */
    GtkWidget *bottom_bar = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 0);
    gtk_widget_set_size_request(bottom_bar, -1, 8);
    gtk_box_pack_end(GTK_BOX(vbox), bottom_bar, FALSE, FALSE, 0);
    g_bottom_bar = bottom_bar;
    g_header_bar = header_bar;

    /* Name the chrome bars so the colour stylesheet can target them, then attach a
     * per-app CSS provider so the bridge can safely repaint them via reload_chrome_css().
     * The selector runs against THIS app's widget names (never untrusted CSS), so a raw
     * page-supplied colour cannot inject styles. */
    gtk_widget_set_name(header_bar, "fz-header-bar");
    gtk_widget_set_name(bottom_bar, "fz-bottom-bar");
    g_css_provider = gtk_css_provider_new();
    gtk_style_context_add_provider_for_screen(gdk_screen_get_default(),
                                              GTK_STYLE_PROVIDER(g_css_provider),
                                              GTK_STYLE_PROVIDER_PRIORITY_APPLICATION);
    reload_chrome_css();

    WebKitUserContentManager *ucm = webkit_web_view_get_user_content_manager(WEBKIT_WEB_VIEW(wv));

    /* Register the page->native message channel BEFORE injecting the script, and
     * connect to the signal before registering it (see the WebKit docs: connecting
     * first avoids a registration/emit race). `tg` is the channel name the injected
     * script uses. */
    g_signal_connect(ucm, "script-message-received::tg", G_CALLBACK(on_script_message), NULL);
    if (!webkit_user_content_manager_register_script_message_handler(ucm, "tg")) {
        fprintf(stderr, "could not register bridge message handler\n");
        return 1;
    }

    /* The per-launch capability must be generated before the script is built; it is
     * baked into the injected top-frame script and checked by the native handler. */
    char cap[33];
    if (!generate_cap(cap)) return 6;
    g_cap = cap;
    char *bridge_js = bridge_script_new(g_cap);
    WebKitUserScript *script = webkit_user_script_new(
        bridge_js,
        WEBKIT_USER_CONTENT_INJECT_TOP_FRAME,
        WEBKIT_USER_SCRIPT_INJECT_AT_DOCUMENT_START,
        NULL, NULL);
    g_free(bridge_js);
    webkit_user_content_manager_add_script(ucm, script);
    webkit_user_script_unref(script);

    /* Expose the globals the bridge/message handlers need (window for maximise/quit,
     * view to prove the current top-level origin). */
    g_window = window;
    g_web_view = wv;

    gtk_widget_show_all(window);

    /* The download signal lives on the (this) context, not the web view. */
    WebKitWebContext *live_ctx = webkit_web_view_get_context(WEBKIT_WEB_VIEW(wv));
    g_signal_connect(wv, "decide-policy", G_CALLBACK(on_decide_policy), NULL);
    g_signal_connect(wv, "permission-request", G_CALLBACK(on_permission_request), NULL);
    g_signal_connect(wv, "run-file-chooser", G_CALLBACK(on_file_chooser), NULL);
    g_signal_connect(wv, "context-menu", G_CALLBACK(on_context_menu), NULL);
    g_signal_connect(live_ctx, "download-started", G_CALLBACK(on_download_started), NULL);
    g_signal_connect(wv, "create", G_CALLBACK(on_create), NULL);
    g_signal_connect(wv, "load-changed", G_CALLBACK(on_load_changed), NULL);
    g_signal_connect(wv, "web-process-terminated", G_CALLBACK(on_web_process_terminated), NULL);
    g_signal_connect(window, "delete-event", G_CALLBACK(on_delete_event), NULL);
    g_signal_connect(window, "destroy", G_CALLBACK(on_destroy), NULL);

    signal(SIGTERM, on_signal);
    signal(SIGINT, on_signal);

    /* Keep reading stdin for `fzbridge:` receiveEvent injections. The launch URL line is
     * already consumed above; the GIOChannel watch receives only the follow-on lines. */
    GIOChannel *stdin_ch = g_io_channel_unix_new(0);
    g_io_channel_set_encoding(stdin_ch, NULL, NULL); /* raw bytes */
    g_io_add_watch(stdin_ch, G_IO_IN | G_IO_HUP | G_IO_ERR,
                   on_stdin_line, NULL);
    g_io_channel_unref(stdin_ch);

    /* No developer tools/extras and no console spam, so a headed run is quiet and the
     * window is a plain consumer surface. Scanner/parser extras stay off by default. */
    WebKitSettings *settings = webkit_web_view_get_settings(WEBKIT_WEB_VIEW(wv));
    g_object_set(settings,
                 "enable-javascript", TRUE,
                 "enable-smooth-scrolling", TRUE,
                 "enable-developer-extras", FALSE,
                 "enable-write-console-messages-to-stdout", FALSE,
                 "javascript-can-access-clipboard", FALSE,
                 "enable-fullscreen", TRUE,
                 "enable-webrtc", FALSE,
                 "enable-media-stream", FALSE, NULL);

    webkit_web_view_load_uri(WEBKIT_WEB_VIEW(wv), url);

    gtk_main();
    return 0;
}
