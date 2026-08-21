/*! Atrium analytics tracker. Docs: /docs/analytics */
(function () {
  "use strict";

  var script =
    document.currentScript ||
    (function () {
      var all = document.getElementsByTagName("script");
      return all[all.length - 1];
    })();
  if (!script) return;

  var data = script.dataset || {};
  var endpoint = data.endpoint || new URL("/api/v1/analytics/collect", script.src).href;
  var heartbeatSeconds = data.heartbeat === undefined ? 60 : parseInt(data.heartbeat, 10);
  var spaEnabled = data.spa !== "false";
  var useStorage = data.storage !== "false";
  var trackLocalhost = data.trackLocalhost === "true";

  if (data.respectDnt === "true") {
    var dnt = navigator.doNotTrack || window.doNotTrack || navigator.msDoNotTrack;
    if (dnt === "1" || dnt === "yes") return;
  }

  var host = location.hostname;
  var isLocal =
    host === "localhost" ||
    host === "127.0.0.1" ||
    host === "[::1]" ||
    host === "" ||
    host.indexOf(".local") === host.length - 6;
  if (isLocal && !trackLocalhost) return;

  function randomId() {
    var bytes = new Uint8Array(12);
    if (window.crypto && window.crypto.getRandomValues) {
      window.crypto.getRandomValues(bytes);
    } else {
      for (var i = 0; i < bytes.length; i++) bytes[i] = Math.floor(Math.random() * 256);
    }
    var raw = "";
    for (var j = 0; j < bytes.length; j++) raw += String.fromCharCode(bytes[j]);
    return btoa(raw).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
  }

  // Storage access throws in some privacy modes; falling through leaves the
  // identifiers unset and lets the server derive them instead.
  function readId(store, key) {
    if (!useStorage) return null;
    try {
      var existing = store.getItem(key);
      if (existing) return existing;
      var fresh = randomId();
      store.setItem(key, fresh);
      return fresh;
    } catch (e) {
      return null;
    }
  }

  var visitorId = readId(window.localStorage, "atrium.vid");
  var sessionId = readId(window.sessionStorage, "atrium.sid");

  var timezone = "";
  try {
    timezone = Intl.DateTimeFormat().resolvedOptions().timeZone || "";
  } catch (e) {
    timezone = "";
  }

  var lastPath = null;
  var pageEnteredAt = Date.now();

  function currentUrl() {
    return location.href.split("#")[0];
  }

  function payload(event) {
    var body = {
      e: event,
      u: currentUrl(),
      tz: timezone,
      lang: navigator.language || "",
      sw: screen.width || 0,
      sh: screen.height || 0,
      t: document.title || "",
    };
    if (visitorId) body.vid = visitorId;
    if (sessionId) body.sid = sessionId;
    if (event === "pageview") body.r = document.referrer || "";
    if (event === "leave" || event === "heartbeat") {
      body.d = Math.max(0, Math.round((Date.now() - pageEnteredAt) / 1000));
      pageEnteredAt = Date.now();
    }
    return JSON.stringify(body);
  }

  // text/plain keeps the request CORS-safelisted, so no preflight round trip.
  var CONTENT_TYPE = "text/plain;charset=UTF-8";

  function send(event, onResult) {
    var body = payload(event);
    if (!onResult && navigator.sendBeacon) {
      try {
        if (navigator.sendBeacon(endpoint, new Blob([body], { type: CONTENT_TYPE }))) return;
      } catch (e) {
        /* fall through to fetch */
      }
    }
    if (!window.fetch) return;
    fetch(endpoint, {
      method: "POST",
      body: body,
      keepalive: true,
      credentials: "omit",
      headers: { "Content-Type": CONTENT_TYPE },
    })
      .then(function (response) {
        return response.ok ? response.json() : null;
      })
      .then(function (json) {
        if (json && onResult) onResult(json);
      })
      .catch(function () {
        /* analytics must never break the page */
      });
  }

  var METRICS = {
    "page-pv": function (d) {
      return d.page && d.page.pageviews;
    },
    "page-uv": function (d) {
      return d.page && d.page.visitors;
    },
    "site-pv": function (d) {
      return d.site && d.site.pageviews;
    },
    "site-uv": function (d) {
      return d.site && d.site.visitors;
    },
    online: function (d) {
      return d.online;
    },
  };

  function render(result) {
    var nodes = document.querySelectorAll("[data-atrium-metric]");
    for (var i = 0; i < nodes.length; i++) {
      var node = nodes[i];
      var reader = METRICS[node.getAttribute("data-atrium-metric")];
      if (!reader) continue;
      var value = reader(result);
      if (typeof value === "number") node.textContent = value.toLocaleString();
    }
  }

  function trackPageview() {
    var path = currentUrl();
    if (path === lastPath) return;
    lastPath = path;
    pageEnteredAt = Date.now();
    send("pageview", function (result) {
      if (result.visitor_id) visitorId = result.visitor_id;
      if (result.session_id) sessionId = result.session_id;
      render(result);
    });
  }

  if (heartbeatSeconds > 0) {
    setInterval(function () {
      if (document.visibilityState === "visible") {
        send("heartbeat", render);
      }
    }, heartbeatSeconds * 1000);
  }

  window.addEventListener("pagehide", function () {
    send("leave");
  });

  if (spaEnabled) {
    ["pushState", "replaceState"].forEach(function (method) {
      var original = history[method];
      if (typeof original !== "function") return;
      history[method] = function () {
        var result = original.apply(this, arguments);
        trackPageview();
        return result;
      };
    });
    window.addEventListener("popstate", trackPageview);
  }

  window.atriumAnalytics = { trackPageview: trackPageview, endpoint: endpoint };
  trackPageview();
})();
