//! The WebAuthn ceremonies. This is the only file that calls the WebAuthn library, so swapping
//! libraries means rewriting this file and nothing else.
//!
//! Everything crosses this boundary as strings: options and browser responses are JSON, and
//! ceremony state is serialized JSON that callers keep in `admin_webauthn_challenges` between
//! the start and finish requests. Credential ids are base64url without padding, the same form
//! the browser reports and `admin_passkeys.credential_id` stores.

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use webauthn_rs::prelude::{
    CredentialID, DiscoverableAuthentication, DiscoverableKey, Passkey, PasskeyRegistration, PublicKeyCredential,
    RegisterPublicKeyCredential, Url, Uuid, Webauthn, WebauthnBuilder,
};
use webauthn_rs_proto::ResidentKeyRequirement;

pub struct Ceremony {
    webauthn: Webauthn,
}

/// The admin a passkey is being registered for.
pub struct RegistrationUser<'a> {
    /// The WebAuthn user handle: `admin_users.webauthn_id`.
    pub webauthn_id: Uuid,
    pub email: &'a str,
    pub display_name: &'a str,
}

/// Result of a `start_*` call.
pub struct Started {
    /// Send to the browser as the response body. It is the library's JSON, so the options sit
    /// under a `publicKey` key (pass that inner object to `parse*OptionsFromJSON`).
    pub options_json: String,
    /// Store in `admin_webauthn_challenges.state_json`; give back to the matching `finish_*`.
    pub state_json: String,
}

pub struct NewPasskey {
    pub credential_id: String,
    /// The serialized passkey for `admin_passkeys.passkey_json`.
    pub passkey_json: String,
}

/// Which admin and credential a sign-in response claims to be, before it is verified.
pub struct Identified {
    /// Matches `admin_users.webauthn_id`.
    pub user_handle: String,
    pub credential_id: String,
}

pub struct Authenticated {
    pub credential_id: String,
    /// Present when the signature counter or backup flags changed; store it back in
    /// `admin_passkeys.passkey_json`. Most synced passkeys never need this.
    pub updated_passkey_json: Option<String>,
}

/// Validates `BASE_URL` for use as the WebAuthn origin and returns it with the relying-party id
/// (its host). Passkeys are bound to a domain, so IP addresses are refused, and plain http is
/// only allowed for `localhost` (browsers treat that as a secure context).
pub fn origin_and_rp_id(base_url: &str) -> Result<(Url, String)> {
    let url = Url::parse(base_url).with_context(|| format!("BASE_URL {base_url:?} is not a valid URL"))?;
    let host = match url.host() {
        Some(url::Host::Domain(d)) => d.to_string(),
        Some(_) => bail!(
            "BASE_URL must use a domain name, not an IP address (passkeys are bound to a domain). \
             For local development use http://localhost:3000 instead of http://127.0.0.1:3000"
        ),
        None => bail!("BASE_URL has no host"),
    };
    match url.scheme() {
        "https" => {}
        "http" if host == "localhost" => {}
        _ => bail!("BASE_URL must be https (http is only allowed for localhost), because browsers only offer passkeys on secure origins"),
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        bail!("BASE_URL must be a bare origin such as https://example.org, without a path");
    }
    Ok((url, host))
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn parse<T: serde::de::DeserializeOwned>(what: &str, json: &str) -> Result<T> {
    // The error text names the type, never the payload: it may carry credential material.
    serde_json::from_str(json).map_err(|e| anyhow!("invalid {what}: {e}"))
}

impl Ceremony {
    /// Builds the relying party from `BASE_URL` (see `origin_and_rp_id`).
    pub fn new(base_url: &str) -> Result<Self> {
        let (origin, rp_id) = origin_and_rp_id(base_url)?;
        let webauthn = WebauthnBuilder::new(&rp_id, &origin)
            .map_err(|e| anyhow!("invalid WebAuthn configuration: {e}"))?
            .rp_name("Troop 15 fundraiser admin")
            .build()
            .map_err(|e| anyhow!("invalid WebAuthn configuration: {e}"))?;
        Ok(Ceremony { webauthn })
    }

    /// Begins registering a passkey for `user`. `existing_credential_ids` are the admin's
    /// current credentials (`PasskeyRow::credential_id`), excluded so the same authenticator is
    /// not registered twice.
    pub fn start_registration(&self, user: &RegistrationUser<'_>, existing_credential_ids: &[String]) -> Result<Started> {
        let exclude = existing_credential_ids
            .iter()
            .map(|id| URL_SAFE_NO_PAD.decode(id).map(CredentialID::from).map_err(|_| anyhow!("stored credential id is not base64url")))
            .collect::<Result<Vec<_>>>()?;
        let (mut options, state) = self
            .webauthn
            .start_passkey_registration(user.webauthn_id, user.email, user.display_name, (!exclude.is_empty()).then_some(exclude))
            .map_err(|e| anyhow!("starting registration failed: {e}"))?;
        // Sign-in has no email field, so the authenticator must keep the credential itself
        // (discoverable). The library asks for `discouraged`; override it before sending.
        if let Some(sel) = options.public_key.authenticator_selection.as_mut() {
            sel.resident_key = Some(ResidentKeyRequirement::Required);
            sel.require_resident_key = true;
        } else {
            bail!("the library returned no authenticator selection to require resident keys on");
        }
        Ok(Started { options_json: serde_json::to_string(&options)?, state_json: serde_json::to_string(&state)? })
    }

    /// Verifies the browser's registration response (`credential.toJSON()`) against the stored
    /// state. The caller must still make sure the credential id is not already registered
    /// (the unique index on `admin_passkeys.credential_id` does).
    pub fn finish_registration(&self, response_json: &str, state_json: &str) -> Result<NewPasskey> {
        let response: RegisterPublicKeyCredential = parse("registration response", response_json)?;
        let state: PasskeyRegistration = parse("registration state", state_json)?;
        let passkey = self
            .webauthn
            .finish_passkey_registration(&response, &state)
            .map_err(|e| anyhow!("registration verification failed: {e}"))?;
        Ok(NewPasskey { credential_id: b64(passkey.cred_id().as_ref()), passkey_json: serde_json::to_string(&passkey)? })
    }

    /// Begins a discoverable sign-in: no user is named, the authenticator picks the credential.
    /// Used for sign-in and for step-up (the caller then checks the user handle is the
    /// signed-in admin).
    pub fn start_authentication(&self) -> Result<Started> {
        let (options, state) = self
            .webauthn
            .start_discoverable_authentication()
            .map_err(|e| anyhow!("starting authentication failed: {e}"))?;
        Ok(Started { options_json: serde_json::to_string(&options)?, state_json: serde_json::to_string(&state)? })
    }

    /// Reads the user handle and credential id out of a sign-in response without verifying it,
    /// so the caller can load that admin's passkeys for `finish_authentication`.
    pub fn identify(&self, response_json: &str) -> Result<Identified> {
        let response: PublicKeyCredential = parse("authentication response", response_json)?;
        let (user, cred_id) = self
            .webauthn
            .identify_discoverable_authentication(&response)
            .map_err(|e| anyhow!("authentication response names no user: {e}"))?;
        Ok(Identified { user_handle: user.to_string(), credential_id: b64(cred_id) })
    }

    /// Verifies a sign-in response against the stored state and the admin's passkeys
    /// (`PasskeyRow::passkey_json` of every passkey the identified admin has).
    pub fn finish_authentication(&self, response_json: &str, state_json: &str, passkey_jsons: &[String]) -> Result<Authenticated> {
        let response: PublicKeyCredential = parse("authentication response", response_json)?;
        let state: DiscoverableAuthentication = parse("authentication state", state_json)?;
        let mut passkeys = passkey_jsons.iter().map(|j| parse::<Passkey>("stored passkey", j)).collect::<Result<Vec<_>>>()?;
        let keys: Vec<DiscoverableKey> = passkeys.iter().map(DiscoverableKey::from).collect();
        let result = self
            .webauthn
            .finish_discoverable_authentication(&response, state, &keys)
            .map_err(|e| anyhow!("authentication verification failed: {e}"))?;
        let mut updated_passkey_json = None;
        for p in &mut passkeys {
            if p.update_credential(&result) == Some(true) {
                updated_passkey_json = Some(serde_json::to_string(p)?);
            }
        }
        Ok(Authenticated { credential_id: b64(result.cred_id().as_ref()), updated_passkey_json })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use webauthn_authenticator_rs::{WebauthnAuthenticator, softpasskey::SoftPasskey};
    use webauthn_rs::prelude::{Base64UrlSafeData, CreationChallengeResponse, RequestChallengeResponse};

    const BASE: &str = "https://fundraiser.test";

    fn ceremony() -> Ceremony {
        Ceremony::new(BASE).unwrap()
    }

    fn user(id: Uuid) -> RegistrationUser<'static> {
        RegistrationUser { webauthn_id: id, email: "a@x.test", display_name: "Alex" }
    }

    fn origin() -> Url {
        Url::parse(BASE).unwrap()
    }

    #[test]
    fn base_url_must_be_a_domain_on_https_or_localhost() {
        assert_eq!(origin_and_rp_id("https://troop15.org").unwrap().1, "troop15.org");
        assert_eq!(origin_and_rp_id("http://localhost:3000").unwrap().1, "localhost");
        for bad in ["http://127.0.0.1:3000", "https://[::1]", "http://troop15.org", "https://troop15.org/app", "nonsense"] {
            assert!(origin_and_rp_id(bad).is_err(), "{bad}");
        }
        let e = origin_and_rp_id("http://127.0.0.1:3000").unwrap_err().to_string();
        assert!(e.contains("localhost"), "{e}");
    }

    #[test]
    fn registration_requests_a_discoverable_credential_and_excludes_existing_ones() {
        let c = ceremony();
        let existing = b64(&[1, 2, 3, 4]);
        let started = c.start_registration(&user(Uuid::new_v4()), std::slice::from_ref(&existing)).unwrap();
        let v: serde_json::Value = serde_json::from_str(&started.options_json).unwrap();
        let pk = &v["publicKey"];
        assert_eq!(pk["authenticatorSelection"]["residentKey"], "required", "{v}");
        assert_eq!(pk["authenticatorSelection"]["requireResidentKey"], true, "{v}");
        assert_eq!(pk["authenticatorSelection"]["userVerification"], "required", "{v}");
        assert_eq!(pk["excludeCredentials"][0]["id"], existing, "{v}");
        assert_eq!(pk["rp"]["id"], "fundraiser.test");
        // State round-trips through a string, as it does through the database.
        serde_json::from_str::<PasskeyRegistration>(&started.state_json).unwrap();
        let none = c.start_registration(&user(Uuid::new_v4()), &[]).unwrap();
        let v: serde_json::Value = serde_json::from_str(&none.options_json).unwrap();
        assert!(v["publicKey"]["excludeCredentials"].as_array().is_none_or(|a| a.is_empty()), "{v}");
    }

    #[test]
    fn authentication_options_are_discoverable() {
        let started = ceremony().start_authentication().unwrap();
        let v: serde_json::Value = serde_json::from_str(&started.options_json).unwrap();
        assert!(v["publicKey"]["allowCredentials"].as_array().is_none_or(|a| a.is_empty()), "{v}");
        assert_eq!(v["publicKey"]["rpId"], "fundraiser.test");
        serde_json::from_str::<DiscoverableAuthentication>(&started.state_json).unwrap();
    }

    #[test]
    fn garbage_input_is_an_error_not_a_panic() {
        let c = ceremony();
        assert!(c.finish_registration("{}", "{}").is_err());
        assert!(c.finish_authentication("nope", "nope", &[]).is_err());
        assert!(c.identify("[]").is_err());
        assert!(c.start_registration(&user(Uuid::new_v4()), &["***".into()]).is_err());
    }

    /// Registers with a software authenticator, then signs in with it, the way a browser would.
    #[test]
    fn register_and_sign_in_round_trip() {
        let c = ceremony();
        let mut authenticator = WebauthnAuthenticator::new(SoftPasskey::new(true));
        let uid = Uuid::new_v4();

        let started = c.start_registration(&user(uid), &[]).unwrap();
        // The software authenticator cannot store resident keys, so ask it for a plain one; a
        // browser would honour the `required` that `registration_requests_a_discoverable_...`
        // checks above.
        let mut options: serde_json::Value = serde_json::from_str(&started.options_json).unwrap();
        options["publicKey"]["authenticatorSelection"] = serde_json::json!({"requireResidentKey": false, "userVerification": "required"});
        let options: CreationChallengeResponse = serde_json::from_value(options).unwrap();
        let reg = authenticator.do_registration(origin(), options).unwrap();
        let new = c.finish_registration(&serde_json::to_string(&reg).unwrap(), &started.state_json).unwrap();
        assert_eq!(new.credential_id, b64(reg.raw_id.as_ref()));

        // Sign in. The software authenticator does not return a user handle the way a real
        // discoverable credential does, so add it as the browser would.
        let started = c.start_authentication().unwrap();
        // A real authenticator finds its own credential; this one needs to be told which.
        let mut options: serde_json::Value = serde_json::from_str(&started.options_json).unwrap();
        options["publicKey"]["allowCredentials"] = serde_json::json!([{"type": "public-key", "id": new.credential_id}]);
        let options: RequestChallengeResponse = serde_json::from_value(options).unwrap();
        let mut assertion = authenticator.do_authentication(origin(), options).unwrap();
        assertion.response.user_handle = Some(Base64UrlSafeData::from(uid.as_bytes().to_vec()));
        let response_json = serde_json::to_string(&assertion).unwrap();

        let who = c.identify(&response_json).unwrap();
        assert_eq!((who.user_handle.as_str(), who.credential_id.as_str()), (uid.to_string().as_str(), new.credential_id.as_str()));
        let done = c.finish_authentication(&response_json, &started.state_json, std::slice::from_ref(&new.passkey_json)).unwrap();
        assert_eq!(done.credential_id, new.credential_id);

        // A second ceremony with a different challenge cannot reuse that response.
        let other = c.start_authentication().unwrap();
        assert!(c.finish_authentication(&response_json, &other.state_json, std::slice::from_ref(&new.passkey_json)).is_err());
        // Nor does it verify against a passkey that is not the signer's.
        let mut stranger = WebauthnAuthenticator::new(SoftPasskey::new(true));
        let s = c.start_registration(&user(Uuid::new_v4()), &[]).unwrap();
        let mut o2: serde_json::Value = serde_json::from_str(&s.options_json).unwrap();
        o2["publicKey"]["authenticatorSelection"] = serde_json::json!({"requireResidentKey": false, "userVerification": "required"});
        let reg2 = stranger.do_registration(origin(), serde_json::from_value(o2).unwrap()).unwrap();
        let other_key = c.finish_registration(&serde_json::to_string(&reg2).unwrap(), &s.state_json).unwrap();
        assert!(c.finish_authentication(&response_json, &started.state_json, &[other_key.passkey_json]).is_err());
    }
}
