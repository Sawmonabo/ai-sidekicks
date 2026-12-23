"use strict";

const message = document.getElementById("message");
const request = document.getElementById("request");
const clock = document.querySelector("[data-seconds]");

function browserName() {
  const agent = navigator.userAgent;
  if (/Edg(?:A|iOS)?\//.test(agent)) return "Microsoft Edge";
  if (/Firefox|FxiOS/.test(agent)) return "Firefox";
  if (/OPR\//.test(agent)) return "Opera";
  if (/Chrome|CriOS/.test(agent)) return "Chrome";
  if (/Safari/.test(agent)) return "Safari";
  return "Browser";
}

if (clock) {
  const hint = document.getElementById("safari");
  if (hint && browserName() === "Safari") hint.hidden = false;
  const copy = document.getElementById("copy");
  const code = document.querySelector("code");
  copy.addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(code.textContent);
      copy.textContent = "Copied";
    } catch {
      message.textContent = "Couldn’t copy · Select and copy the code instead";
    }
  });

  // Run from the server's remaining lifetime, including time spent in a background tab.
  const deadline = Date.now() + Number(clock.dataset.seconds) * 1000;
  function updateClock() {
    const remaining = deadline - Date.now();
    if (remaining <= 0) {
      code.hidden = true;
      copy.disabled = true;
      clock.textContent = "0:00";
      location.reload();
      return;
    }
    const seconds = Math.ceil(remaining / 1000);
    clock.textContent = Math.floor(seconds / 60) + ":" + String(seconds % 60).padStart(2, "0");
    setTimeout(updateClock, remaining - (seconds - 1) * 1000);
  }
  updateClock();
}

if (request) {
  const requestUri = new URL(location.href).searchParams.get("request_uri");
  const name = document.getElementById("name");
  const time = document.querySelector("[data-created]");
  const created = new Date(Number(time.dataset.created) * 1000);
  time.dateTime = created.toISOString();
  time.textContent = created.toLocaleString(undefined, {
    month: "short",
    day: "numeric",
    hour: "numeric",
    minute: "2-digit",
    hour12: true,
  });

  async function post(path, body) {
    let response;
    let result;
    try {
      response = await fetch(path, {
        method: "POST",
        mode: "same-origin",
        credentials: "omit",
        redirect: "manual",
        headers: {
          "Content-Type": "application/json",
          "X-Sidekicks-Sign-In-Action": request.dataset.action,
        },
        body: JSON.stringify({ requestUri, ...body }),
      });
      if (body.decline && response.type === "opaqueredirect") {
        // A fetch must never follow the redirect to loopback. Navigate the tab instead.
        location.assign(request.dataset.decline);
        return;
      }
      result = await response.json();
    } catch (error) {
      const detail = response ? request.dataset.refused : request.dataset.unreachable;
      message.textContent = detail + " · Try again";
      throw error;
    }
    if (!response.ok) {
      if (result.code === "account.signIn.requestExpired") {
        location.reload();
      } else if (response.status === 429) {
        message.textContent = "Too many requests · Try again later";
      } else {
        const detail =
          result.code === "account.passkey.verificationFailed"
            ? request.dataset.passkeyFailure
            : request.dataset.refused;
        message.textContent = detail + " · Try again";
      }
      throw new Error(result.code);
    }
    return result;
  }

  async function approve() {
    let registration;
    let attestation;
    if (name) {
      registration = await post(request.dataset.register, { displayName: name.value });
      const publicKey = PublicKeyCredential.parseCreationOptionsFromJSON(registration.options);
      attestation = await navigator.credentials.create({ publicKey });
      if (!attestation) throw new Error("Registration canceled");
    }
    const authentication = await post(
      request.dataset.authenticate,
      attestation ? { credentialId: attestation.id } : {},
    );
    const publicKey = PublicKeyCredential.parseRequestOptionsFromJSON(authentication.options);
    const assertion = await navigator.credentials.get({ publicKey });
    if (!assertion) throw new Error("Authentication canceled");
    const result = await post(
      location.pathname,
      attestation
        ? {
            registrationTransactionId: registration.transactionId,
            attestation,
            authenticationTransactionId: authentication.transactionId,
            assertion,
            browser: browserName(),
          }
        : { transactionId: authentication.transactionId, response: assertion },
    );

    const target = new URL(result.redirectTo);
    const fallback = document.getElementById("fallback");
    fallback.href = request.dataset.codePage + target.search;
    request.hidden = true;
    fallback.hidden = false;
    // Back from a blocked loopback navigation must open the code, even after a full reload.
    if (target.origin !== location.origin) history.replaceState(null, "", fallback.href);
    location.assign(target.href);
  }

  async function decide(decline) {
    const fields = request.querySelector("fieldset");
    if (fields.disabled) return;
    fields.disabled = true;
    message.textContent = "";
    try {
      if (decline) await post(location.pathname, { decline: true });
      else await approve();
    } catch {
      fields.disabled = false;
      if (!message.textContent) {
        message.textContent = decline
          ? "Couldn’t decline · Try again"
          : request.dataset.passkeyFailure + " · Try again";
      }
    }
  }

  request.addEventListener("submit", (event) => {
    event.preventDefault();
    if (name && !name.value.trim()) {
      message.textContent = "Enter a name";
      name.focus();
      return;
    }
    decide(false);
  });
  document.getElementById("decline").addEventListener("click", () => decide(true));
}
