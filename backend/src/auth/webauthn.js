// Passkey ceremonies for the admin pages. Plain ES2020, no dependencies. Pages only add markup:
//   button[data-passkey-login]                        sign in
//   form[data-passkey-register][data-start-url][data-finish-url]   enroll a passkey
//   form[data-step-up]                                confirm with a passkey, then submit
// Errors are shown in the nearest [data-passkey-error] (or an alert).
(function () {
  "use strict";

  var UNSUPPORTED = "This browser does not support passkeys";

  function supported() {
    return !!(window.PublicKeyCredential && navigator.credentials &&
      PublicKeyCredential.parseCreationOptionsFromJSON &&
      PublicKeyCredential.parseRequestOptionsFromJSON);
  }

  function showError(scope, message) {
    var el = (scope && scope.querySelector && scope.querySelector("[data-passkey-error]")) ||
      document.querySelector("[data-passkey-error]");
    if (el) {
      el.textContent = message;
    } else {
      alert(message);
    }
  }

  function clearError(scope) {
    var el = (scope && scope.querySelector && scope.querySelector("[data-passkey-error]")) ||
      document.querySelector("[data-passkey-error]");
    if (el) el.textContent = "";
  }

  // POSTs JSON and returns the parsed body; throws an Error with the server's message on failure.
  async function post(url, body) {
    var resp = await fetch(url, {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
    var data = null;
    try { data = await resp.json(); } catch (e) { /* not JSON */ }
    if (!resp.ok) {
      var err = new Error((data && data.error) || "Something went wrong. Please try again.");
      // The server wants a fresh passkey check first (see account.rs `step_up_required_json`).
      err.stepUp = !!(data && data.step_up);
      throw err;
    }
    return data || {};
  }

  // The browser's own message for a dismissed prompt is cryptic; say something plain instead.
  function friendly(e) {
    if (e && (e.name === "NotAllowedError" || e.name === "AbortError")) {
      return "The passkey prompt was cancelled or timed out. Please try again.";
    }
    if (e && e.name === "InvalidStateError") {
      return "This passkey is already registered.";
    }
    return (e && e.message) || "Something went wrong. Please try again.";
  }

  async function getAssertion(startUrl, finishUrl) {
    var started = await post(startUrl, {});
    var publicKey = PublicKeyCredential.parseRequestOptionsFromJSON(started.options.publicKey);
    // Ignore any `mediation` in the options: it is a button click, not autofill, so use the
    // default ("optional") prompt rather than "conditional".
    var credential = await navigator.credentials.get({ publicKey: publicKey, mediation: "optional" });
    if (!credential) throw new Error("No passkey was chosen.");
    return post(finishUrl, { challenge_id: started.challenge_id, response: credential.toJSON() });
  }

  function follow(result) {
    if (result.redirect) {
      location.assign(result.redirect);
    } else if (typeof result.html === "string") {
      document.open();
      document.write(result.html);
      document.close();
    }
  }

  function wireLogin(button) {
    button.addEventListener("click", async function () {
      clearError(button.parentNode);
      if (!supported()) return showError(document, UNSUPPORTED);
      button.disabled = true;
      try {
        follow(await getAssertion("/admin/login/start", "/admin/login/finish"));
      } catch (e) {
        showError(document, friendly(e));
        button.disabled = false;
      }
    });
  }

  function wireRegister(form) {
    form.addEventListener("submit", async function (ev) {
      ev.preventDefault();
      clearError(form);
      if (!supported()) return showError(form, UNSUPPORTED);
      var submit = form.querySelector("[type=submit]");
      if (submit) submit.disabled = true;
      try {
        var started;
        try {
          started = await post(form.dataset.startUrl, {});
        } catch (e) {
          if (!e.stepUp) throw e;
          // Last passkey check is stale: confirm it's the same person, then ask again.
          await getAssertion("/admin/verify/start", "/admin/verify/finish");
          started = await post(form.dataset.startUrl, {});
        }
        var publicKey = PublicKeyCredential.parseCreationOptionsFromJSON(started.options.publicKey);
        var credential = await navigator.credentials.create({ publicKey: publicKey });
        if (!credential) throw new Error("No passkey was created.");
        var body = { challenge_id: started.challenge_id, response: credential.toJSON() };
        var nickname = form.elements && form.elements.nickname;
        if (nickname && nickname.value) body.nickname = nickname.value;
        follow(await post(form.dataset.finishUrl, body));
      } catch (e) {
        showError(form, friendly(e));
        if (submit) submit.disabled = false;
      }
    });
  }

  function wireStepUp(form) {
    var handler = async function (ev) {
      ev.preventDefault();
      clearError(form);
      if (!supported()) return showError(form, UNSUPPORTED);
      try {
        await getAssertion("/admin/verify/start", "/admin/verify/finish");
      } catch (e) {
        // Cancelled or failed: leave the page as it is.
        showError(form, friendly(e));
        return;
      }
      // Verified. Submit for real; form.submit() does not fire the submit event, but remove the
      // handler anyway in case a page script calls requestSubmit().
      form.removeEventListener("submit", handler);
      form.submit();
    };
    form.addEventListener("submit", handler);
  }

  function init() {
    document.querySelectorAll("button[data-passkey-login]").forEach(wireLogin);
    document.querySelectorAll("form[data-passkey-register][data-start-url][data-finish-url]").forEach(wireRegister);
    document.querySelectorAll("form[data-step-up]").forEach(wireStepUp);
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", init);
  } else {
    init();
  }
})();
