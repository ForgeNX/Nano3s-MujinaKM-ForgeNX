// Credentials for changes. Loaded first on every page. When the device has
// a password set (Display > Password) or an API token configured,
// POST/PATCH/PUT/DELETE need "Authorization: Bearer <credential>"; reads stay
// open. On the first 401 this asks once: for the password, which it trades
// for a 24-hour session token (the password itself is never kept in the
// browser), or, on a device with only an API token, for the token. The
// session or token is kept in this browser.
(function () {
  "use strict";
  var KEY = "mujina-api-token";
  var ASK_TOKEN = "This device requires an API token for changes. Enter it:";
  var ASK_PASSWORD = "This miner has a password for changes. Enter it:";

  function getToken() {
    try { return localStorage.getItem(KEY); } catch (e) { return null; }
  }
  function setToken(t) {
    try { localStorage.setItem(KEY, t); } catch (e) { /* not persisted */ }
  }
  function isWrite(method) {
    var m = String(method || "GET").toUpperCase();
    return m !== "GET" && m !== "HEAD" && m !== "OPTIONS";
  }
  function sameOrigin(url) {
    try { return new URL(url, location.href).origin === location.origin; } catch (e) { return false; }
  }
  // The login and password endpoints answer for themselves: a wrong
  // password there is the page's to show, not a reason to ask again.
  function isAuthRoute(url) {
    try { return new URL(url, location.href).pathname.indexOf("/api/v0/auth") === 0; } catch (e) { return false; }
  }
  function withAuth(init, token) {
    var headers = new Headers(init.headers || {});
    headers.set("Authorization", "Bearer " + token);
    return Object.assign({}, init, { headers: headers });
  }

  var origFetch = window.fetch.bind(window);

  // Asks once for what this device wants: its password (logged in with, and
  // the session kept) or its API token. Resolves to the credential, or null.
  function askCredential() {
    return origFetch("/api/v0/auth").then(function (r) {
      return r.ok ? r.json() : {};
    }).catch(function () { return {}; }).then(function (a) {
      if (!a.password_set) {
        var t = window.prompt(ASK_TOKEN);
        t = t && t.trim();
        if (t) setToken(t);
        return t || null;
      }
      var p = window.prompt(ASK_PASSWORD);
      if (!p) return null;
      return origFetch("/api/v0/auth/login", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ password: p })
      }).then(function (r) {
        return r.json().catch(function () { return {}; }).then(function (j) {
          if (!r.ok || !j.token) {
            window.alert("Not logged in: " + (j.error || ("HTTP " + r.status)));
            return null;
          }
          setToken(j.token);
          return j.token;
        });
      });
    });
  }

  window.fetch = function (input, init) {
    init = init || {};
    var url = typeof input === "string" ? input : input.url;
    var method = init.method || (typeof input === "string" ? "GET" : input.method);
    if (!isWrite(method) || !sameOrigin(url) || isAuthRoute(url)) return origFetch(input, init);
    var token = getToken();
    return origFetch(input, token ? withAuth(init, token) : init).then(function (r) {
      if (r.status !== 401) return r;
      return askCredential().then(function (fresh) {
        return fresh ? origFetch(input, withAuth(init, fresh)) : r; // one ask, one retry
      });
    });
  };

  var origOpen = XMLHttpRequest.prototype.open;
  var origSend = XMLHttpRequest.prototype.send;
  XMLHttpRequest.prototype.open = function (method, url) {
    this._mujinaWrite = isWrite(method) && sameOrigin(url);
    return origOpen.apply(this, arguments);
  };
  XMLHttpRequest.prototype.send = function () {
    if (this._mujinaWrite) {
      var token = getToken();
      if (token) this.setRequestHeader("Authorization", "Bearer " + token);
      this.addEventListener("loadend", function () {
        // An upload is not replayed automatically: log in, then ask for a retry.
        if (this.status === 401) {
          askCredential().then(function (t) { if (t) window.alert("Logged in. Please retry."); });
        }
      });
    }
    return origSend.apply(this, arguments);
  };

  window.mujinaClearToken = function () {
    try { localStorage.removeItem(KEY); } catch (e) { /* nothing stored */ }
  };
  window.mujinaSetToken = setToken;
})();
