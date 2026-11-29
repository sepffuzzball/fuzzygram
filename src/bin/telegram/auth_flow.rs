//! UI-agnostic TDLib **sign-in / auth-flow** controller plus an egui render fn.
//!
//! This module owns the whole sign-in state machine for the TDLib authorization
//! states. It never touches the session, never draws anything itself (except the
//! [`show`] render fn), and never performs a side-effect other than issuing the
//! exact correlated TDLib requests it returns as [`Command::Send`]. The lead
//! advances auth by routing every raw `updateAuthorizationState` object into
//! [`AuthFlow::on_state`], routes correlated replies into [`AuthFlow::on_reply`],
//! dispatches each returned [`Command`] verbatim to its client, and calls [`show`]
//! each frame to render the current step and collect the next commands.
//!
//! # What this module owns
//!
//! - **The full sign-in step** ([`AuthStep`]) the UI should display, derived from
//!   each TDLib `authorizationState*`: phone, QR (other-device confirmation),
//!   code (with delivery type, next type and a server-timeout resend countdown),
//!   email address, email code, 2-step password (with hint / recovery), user
//!   registration (first/last name + explicit ToS acceptance), logging out,
//!   closing, closed, ready and a waiting/unknown state.
//! - **The recovery sub-flow.** "Forgot password" arms a
//!   [`RecoveryCode`](AuthStep::RecoveryCode) step, the recovery code is checked,
//!   then the user may (optionally) set a new password and hint before the
//!   password is actually recovered. While recovery is in progress the controller
//!   refuses to clobber the recovery step with the repeated
//!   `authorizationStateWaitPassword` the server sends.
//! - **Exact correlation + one-in-flight.** Every request is stamped with a unique
//!   `fzau`-prefixed `@extra` token; a reply is applied only for the matching
//!   token *and* the current auth [`Epoch`]. At most one request may be in flight
//!   at a time — a second action while one is pending is a no-op, fail closed.
//! - **A log-out confirmation gate.** "Log out" is armed first; only an explicit
//!   confirmation actually issues the `logOut` request (fail closed).
//! - **Secret hygiene.** Code, password, recovery code and new-password values are
//!   wrapped in [`Secret`] (masked in `Debug`, cleared after being sent), and the
//!   raw request JSON in [`Command::Send`] redacts those fields in `Debug` so a
//!   typed password never lands in a log line.
//!
//! # Trust / correctness contract
//!
//! * **No optimistic mutation.** The step changes only from TDLib state updates;
//!   a submit never flips the displayed step by itself (the correlated `ok` /
//!   server update does, or an `error` leaves it as it was).
//! * **Exact correlation + epoch discard.** Replies with a foreign `fzau` token,
//!   a token that was superseded, or a token recorded under an older epoch are
//!   dropped. [`AuthFlow::reset`] advances the epoch and clears the pending
//!   request, so anything that arrives after an auth reset cannot resurrect stale
//!   sign-in state.
//! * **Fail closed.** The resend button stays disabled until the server timeout
//!   elapses; ToS registration requires an explicit accept *before* `registerUser`
//!   is issued; log out needs an explicit confirm; and an `error` reply becomes a
//!   user-visible message that never echoes the typed secret.
//! * **Testable time.** No `Instant::now()` is used in logic: the countdown anchor
//!   and elapsed checks all take an `Instant` parameter, so the resend gate is
//!   fully deterministic under test.
//!
//! # Pinned schema (`td_api.tl`)
//!
//! ```text
//! authenticationCodeInfo phone_number:string type:AuthenticationCodeType
//!     next_type:AuthenticationCodeType timeout:int32 = AuthenticationCodeInfo; // :79
//! termsOfService text:formattedText min_user_age:int32 show_popup:Bool = TermsOfService; // :204
//! authorizationStateWaitPhoneNumber = AuthorizationState;                      // :226
//! authorizationStateWaitEmailAddress allow_apple_id:Bool allow_google_id:Bool = AuthorizationState; // :239
//! authorizationStateWaitEmailCode allow_apple_id:Bool allow_google_id:Bool
//!     code_info:emailAddressAuthenticationCodeInfo email_address_reset_state = AuthorizationState; // :246
//! authorizationStateWaitCode code_info:authenticationCodeInfo = AuthorizationState; // :250
//! authorizationStateWaitOtherDeviceConfirmation link:string = AuthorizationState; // :254
//! authorizationStateWaitRegistration terms_of_service:termsOfService = AuthorizationState; // :259
//! authorizationStateWaitPassword password_hint:string has_recovery_email_address:Bool
//!     has_passport_data:Bool recovery_email_address_pattern:string = AuthorizationState; // :267
//! authorizationStateReady = AuthorizationState;                                 // :270
//! authorizationStateLoggingOut = AuthorizationState;                           // :273
//! authorizationStateClosing = AuthorizationState;                              // :277
//! authorizationStateClosed = AuthorizationState;                               // :281
//! setAuthenticationPhoneNumber phone_number:string settings:phoneNumberAuthenticationSettings = Ok; // :12717
//! setAuthenticationEmailAddress email_address:string = Ok;                     // :12735
//! resendAuthenticationCode reason:ResendCodeReason = Ok;                       // :12740
//! checkAuthenticationEmailCode code:EmailAddressAuthentication = Ok;           // :12744
//! checkAuthenticationCode code:string = Ok;                                   // :12747
//! requestQrCodeAuthentication other_user_ids:vector<int53> = Ok;               // :12753
//! registerUser first_name:string last_name:string disable_notification:Bool = Ok; // :12779
//! checkAuthenticationPassword password:string = Ok;                           // :12787
//! requestAuthenticationPasswordRecovery = Ok;                                 // :12791
//! checkAuthenticationPasswordRecoveryCode recovery_code:string = Ok;           // :12795
//! recoverAuthenticationPassword recovery_code:string new_password:string new_hint:string = Ok; // :12802
//! logOut = Ok;                                                                // :12821
//! resendCodeReasonUserRequest = ResendCodeReason;                             // :7972
//! ```
//!
//! `int53` user ids are accepted as JSON numbers (TDLib tolerates both forms on
//! requests; strictly the ids here are deliberately small for the QR array).

use std::fmt;
use std::time::{Duration, Instant};

use eframe::egui;
use serde_json::{Value, json};

use super::mini_apps::Epoch;

/// Prefix for every `@extra` token this module generates. Chosen to be neither a
/// prefix of, nor prefixed by, any other `fz…` tag in the crate.
pub const TOKEN_PREFIX: &str = "fzau";

/// Whether `extra` is one of this module's own correlation tokens (a `fzau` hex token).
#[must_use]
pub fn is_auth_flow_extra(extra: &str) -> bool {
    extra.strip_prefix(TOKEN_PREFIX).is_some_and(|token| {
        u64::from_str_radix(token, 16).is_ok_and(|number| format!("{number:x}") == token)
    })
}

/// Configuration for the controller. All values are safe defaults.
#[derive(Debug, Clone)]
pub struct Config {
    /// Number of modules forming the quiet zone rendered around a QR code (the QR
    /// spec minimum is 4; the value is a hard lower bound on the drawn border).
    pub qr_quiet_zone: usize,
}

impl Default for Config {
    fn default() -> Self {
        Config { qr_quiet_zone: 4 }
    }
}

/// An output side-effect the lead must perform.
#[derive(Clone, PartialEq, Eq)]
pub enum Command {
    /// A raw TDLib request JSON to send verbatim.
    Send(String),
}

impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Command::Send(json) => write!(f, "Send({})", redact_request(json)),
        }
    }
}

/// A credential the user types. Its `Debug` never prints the value, so code,
/// password and recovery code cannot leak into logs or panic output, and it can be
/// cleared (best-effort zeroized) once it has been sent.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(Option<String>);

impl Secret {
    /// An empty (not-yet-typed) secret.
    #[must_use]
    pub fn new() -> Self {
        Secret(None)
    }

    /// A secret holding `value`.
    #[cfg(test)]
    pub fn from(value: impl Into<String>) -> Self {
        Secret(Some(value.into()))
    }

    /// Whether the secret holds no content (including never being typed into).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.as_deref().is_none_or(str::is_empty)
    }

    /// The value as a string, when one has been entered.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        self.0.as_deref()
    }

    /// Mutable access to the backing buffer, creating one if the field was never
    /// touched (egui `TextEdit` requires a live `&mut String`).
    pub fn text_mut(&mut self) -> &mut String {
        self.0.get_or_insert_with(String::new)
    }

    /// Take the value out, leaving the secret empty (best-effort zeroization).
    pub fn take(&mut self) -> Option<String> {
        self.0.take()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret")
    }
}

/// The step of the sign-in flow the UI should present. Built by [`AuthFlow::on_state`]
/// from each `authorizationState*`, plus the two recovery sub-steps the controller
/// enters after a user action. Contains no secret values (those live in
/// [`AuthUiState`]).
#[derive(Clone, PartialEq, Eq)]
pub enum AuthStep {
    /// An unknown / transitional state (e.g. waiting for TDLib parameters).
    Waiting,
    /// `authorizationStateWaitPhoneNumber`.
    Phone,
    /// `authorizationStateWaitCode`.
    Code(CodeStep),
    /// `authorizationStateWaitEmailAddress`.
    Email(EmailStep),
    /// `authorizationStateWaitEmailCode`.
    EmailCode(EmailCodeStep),
    /// `authorizationStateWaitPassword`.
    Password(PasswordStep),
    /// `authorizationStateWaitOtherDeviceConfirmation` (QR login).
    Qr { link: String },
    /// `authorizationStateWaitRegistration`.
    Registration(RegistrationStep),
    /// 2-step password recovery: enter the emailed recovery code.
    RecoveryCode { email_pattern: String },
    /// 2-step password recovery: set (optionally) a new password + hint.
    RecoverPassword,
    /// `authorizationStateLoggingOut`.
    LoggingOut,
    /// `authorizationStateClosing`.
    Closing,
    /// `authorizationStateClosed`.
    Closed,
    /// `authorizationStateReady`.
    Ready,
}

impl fmt::Debug for AuthStep {
    // A sign-in step is never logged with a secret; the only value that can carry
    // one is the QR login link (which embeds a one-time token), so it is redacted.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AuthStep::Qr { .. } => f.debug_struct("Qr").field("link", &"<redacted>").finish(),
            AuthStep::Code(step) => f.debug_tuple("Code").field(step).finish(),
            AuthStep::Email(step) => f.debug_tuple("Email").field(step).finish(),
            AuthStep::EmailCode(step) => f.debug_tuple("EmailCode").field(step).finish(),
            AuthStep::Password(step) => f.debug_tuple("Password").field(step).finish(),
            AuthStep::Registration(step) => f.debug_tuple("Registration").field(step).finish(),
            AuthStep::RecoveryCode { email_pattern } => f
                .debug_struct("RecoveryCode")
                .field("email_pattern", email_pattern)
                .finish(),
            AuthStep::Waiting => f.write_str("Waiting"),
            AuthStep::Phone => f.write_str("Phone"),
            AuthStep::RecoverPassword => f.write_str("RecoverPassword"),
            AuthStep::LoggingOut => f.write_str("LoggingOut"),
            AuthStep::Closing => f.write_str("Closing"),
            AuthStep::Closed => f.write_str("Closed"),
            AuthStep::Ready => f.write_str("Ready"),
        }
    }
}

/// A step for a `authorizationStateWaitCode` state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeStep {
    /// Phone number the code was sent to.
    pub phone_number: String,
    /// How the code was delivered.
    pub delivery: CodeDelivery,
    /// The next delivery type, if TDLib will try another (e.g. a call after an SMS).
    pub next_type: Option<CodeDelivery>,
    /// Server-reported timeout, in seconds, before a resend is allowed.
    pub timeout_seconds: i32,
}

/// A step for a `authorizationStateWaitEmailAddress` state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailStep {
    /// True if authorization through Apple ID is allowed.
    pub allow_apple_id: bool,
    /// True if authorization through Google ID is allowed.
    pub allow_google_id: bool,
}

/// A step for a `authorizationStateWaitEmailCode` state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailCodeStep {
    /// True if authorization through Apple ID is allowed.
    pub allow_apple_id: bool,
    /// True if authorization through Google ID is allowed.
    pub allow_google_id: bool,
    /// Masked email address the code was sent to (e.g. `a***@example.com`).
    pub email_pattern: String,
    /// Expected length of the email code.
    pub length: i32,
}

/// A step for a `authorizationStateWaitPassword` state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasswordStep {
    /// Hint for the password; may be empty.
    pub password_hint: String,
    /// True if a recovery email address has been set up.
    pub has_recovery_email_address: bool,
    /// True if some Telegram Passport elements were saved.
    pub has_passport_data: bool,
    /// Pattern of the email address to which the recovery email was sent; empty
    /// until a recovery email has been sent.
    pub recovery_email_address_pattern: String,
}

/// A step for a `authorizationStateWaitRegistration` state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistrationStep {
    /// Terms of service text.
    pub terms_text: String,
    /// Minimum user age required by the ToS (`0` = none).
    pub min_user_age: i32,
}

/// How an authentication code was delivered. Encapsulates the identifying fields
/// of each `authenticationCodeType*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeDelivery {
    TelegramMessage {
        length: i32,
    },
    Sms {
        length: i32,
    },
    SmsWord {
        first_letter: String,
    },
    SmsPhrase {
        first_word: String,
    },
    Call {
        length: i32,
    },
    FlashCall {
        pattern: String,
    },
    MissedCall {
        phone_number_prefix: String,
        length: i32,
    },
    Fragment {
        url: String,
        length: i32,
    },
    FirebaseAndroid {
        length: i32,
    },
    FirebaseIos {
        push_timeout: i32,
        length: i32,
    },
    Unknown {
        type_name: String,
    },
}

impl CodeDelivery {
    /// A human-readable label for the delivery method.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            CodeDelivery::TelegramMessage { .. } => "Telegram message".to_string(),
            CodeDelivery::Sms { .. } => "SMS".to_string(),
            CodeDelivery::SmsWord { .. } => "SMS word".to_string(),
            CodeDelivery::SmsPhrase { .. } => "SMS phrase".to_string(),
            CodeDelivery::Call { .. } => "voice call".to_string(),
            CodeDelivery::FlashCall { .. } => "flash call".to_string(),
            CodeDelivery::MissedCall { .. } => "missed call".to_string(),
            CodeDelivery::Fragment { .. } => "Fragment".to_string(),
            CodeDelivery::FirebaseAndroid { .. } => "Firebase (Android)".to_string(),
            CodeDelivery::FirebaseIos { .. } => "Firebase (iOS)".to_string(),
            CodeDelivery::Unknown { type_name } => type_name.to_string(),
        }
    }
}

/// The host-owned, ephemeral form state. Holds every editable input; secrets are
/// wrapped in [`Secret`] so `Debug` never prints them. Reset alongside the
/// controller on auth loss / account switch.
#[derive(Clone, PartialEq, Eq)]
pub struct AuthUiState {
    /// Phone number entry (Phone step, kept after submit for correction).
    pub phone: String,
    /// Login code (Code step, secret, cleared after submit).
    pub code: Secret,
    /// Email address entry (Email step).
    pub email_address: String,
    /// Email code (EmailCode step, secret, cleared after submit).
    pub email_code: Secret,
    /// 2-step password (Password step, secret, cleared after submit).
    pub password: Secret,
    /// First name for registration.
    pub first_name: String,
    /// Last name for registration.
    pub last_name: String,
    /// 2-step recovery code (secret; kept through the recovery flow).
    pub recovery_code: Secret,
    /// New 2-step password (secret; cleared after recover).
    pub new_password: Secret,
    /// New password hint.
    pub new_hint: String,
    /// Explicit ToS acceptance (registration).
    pub accept_tos: bool,
}

impl Default for AuthUiState {
    fn default() -> Self {
        AuthUiState {
            phone: String::new(),
            code: Secret::new(),
            email_address: String::new(),
            email_code: Secret::new(),
            password: Secret::new(),
            first_name: String::new(),
            last_name: String::new(),
            recovery_code: Secret::new(),
            new_password: Secret::new(),
            new_hint: String::new(),
            accept_tos: false,
        }
    }
}

impl AuthUiState {
    /// Build an empty UI state.
    #[cfg(test)]
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop all ephemeral UI state (auth loss / account switch).
    #[cfg(test)]
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

impl fmt::Debug for AuthUiState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthUiState")
            .field("phone", &self.phone)
            .field("code", &self.code)
            .field("email_address", &self.email_address)
            .field("email_code", &self.email_code)
            .field("password", &self.password)
            .field("first_name", &self.first_name)
            .field("last_name", &self.last_name)
            .field("recovery_code", &self.recovery_code)
            .field("new_password", &self.new_password)
            .field("new_hint", &self.new_hint)
            .field("accept_tos", &self.accept_tos)
            .finish()
    }
}

/// Whether the raw request JSON ever exposes a secret field.
fn redact_request(raw: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(raw) else {
        return raw.to_string();
    };
    redact_value(&mut value);
    serde_json::to_string(&value).unwrap_or_else(|_| raw.to_string())
}

/// Mutate a value tree so every secret field (`code`, `password`, `new_password`,
/// `recovery_code`) becomes a placeholder. Nested objects (e.g. the
/// `emailAddressAuthenticationCode` within `checkAuthenticationEmailCode`) are
/// covered recursively.
fn redact_value(value: &mut Value) {
    if let Value::Object(map) = value {
        for key in ["code", "password", "new_password", "recovery_code"] {
            if let Some(field) = map.get_mut(key)
                && *field != Value::Null
            {
                *field = Value::String("•".to_string());
            }
        }
        for child in map.values_mut() {
            redact_value(child);
        }
    }
}

/// Map a raw TDLib error message to a safe, friendly detail string. Only a fixed
/// allowlist of known codes is passed through (each with friendly wording); anything
/// else collapses to a generic phrase, so a raw server message (which can carry a
/// typed secret or a cryptic string) is never echoed to the user or a log. The
/// numeric error code is preserved separately by the caller.
fn friendly_error_detail(message: &str) -> &str {
    match message {
        "PHONE_CODE_INVALID" => "the login code is invalid",
        "PHONE_CODE_EXPIRED" => "the login code has expired",
        "PHONE_NUMBER_INVALID" => "the phone number is invalid",
        "PHONE_NUMBER_UNOCCUPIED" => "this phone number is not registered",
        "PHONE_NUMBER_OCCUPIED" => "this phone number is already in use",
        "PASSWORD_HASH_INVALID" => "the password is incorrect",
        "EMAIL_UNCONFIRMED" => "the email is not yet confirmed",
        "EMAIL_INVALID" => "the email address is invalid",
        "INVALID_EMAIL_ADDRESS" => "the email address is invalid",
        "SESSION_REVOKED" => "the session was revoked",
        _ if message.starts_with("FLOOD_WAIT_") => "too many requests, try again in a moment",
        _ => "the server rejected the request",
    }
}

/// A pending, not-yet-correlated request.
#[derive(Debug, Clone)]
struct Pending {
    token: String,
    kind: PendingKind,
    epoch: Epoch,
}

/// What a pending request was for, so the correlated reply can drive the right
/// state transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingKind {
    /// `requestAuthenticationPasswordRecovery`: only the correlated `ok` moves the
    /// flow from the Password step to the RecoveryCode step; an `error` leaves the
    /// user on Password (with the safe message shown), so a failed recovery request
    /// can be retried.
    RecoveryRequest,
    /// `checkAuthenticationPasswordRecoveryCode`: an `ok` reply moves to the
    /// new-password step.
    RecoveryCheck,
    /// Any other correlated request; an `ok` reply just clears the pending slot.
    Auth,
}

/// The sign-in controller. The lead owns it, routes each `authorizationState*`
/// through [`on_state`](AuthFlow::on_state) and each raw reply through
/// [`on_reply`](AuthFlow::on_reply), dispatches the returned [`Command`]s, and
/// calls [`show`] to render the current step.
pub struct AuthFlow {
    cfg: Config,
    epoch: Epoch,
    step: AuthStep,
    pending: Option<Pending>,
    next_token: u64,
    message: Option<String>,
    logout_armed: bool,
    code_sent_at: Option<Instant>,
    code_timeout_seconds: i32,
    /// The most recent `authorizationStateWaitPassword` payload. Kept so recovery can
    /// return to the Password step (a "Back to password" action) and so the recovery
    /// code step can be entered without clobbering the stored pattern.
    last_password: Option<PasswordStep>,
}

impl Default for AuthFlow {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl AuthFlow {
    /// Build a controller with the given configuration.
    #[must_use]
    pub fn new(cfg: Config) -> Self {
        AuthFlow {
            cfg,
            epoch: Epoch(0),
            step: AuthStep::Waiting,
            pending: None,
            next_token: 0,
            message: None,
            logout_armed: false,
            code_sent_at: None,
            code_timeout_seconds: 0,
            last_password: None,
        }
    }

    // ------------------------------------------------------------- auth state

    /// Build the step to display from a raw `authorizationState*` object. Called
    /// once per `updateAuthorizationState`; it replaces the current step (except
    /// that, while a 2-step recovery is in progress, a repeated
    /// `authorizationStateWaitPassword` does not clobber the recovery sub-step).
    pub fn on_state(&mut self, state: &Value) {
        self.message = None;
        let ty = type_str(state).unwrap_or("");
        match ty {
            "authorizationStateWaitPhoneNumber" => {
                self.step = AuthStep::Phone;
            }
            "authorizationStateWaitCode" => {
                let new_code = parse_code_step(state);
                self.code_timeout_seconds = new_code.timeout_seconds;
                self.step = AuthStep::Code(new_code);
                // Every (re)delivery of the code step restarts the resend countdown,
                // so a fresh code always starts from a full timeout (fail closed).
                self.code_sent_at = None;
            }
            "authorizationStateWaitEmailAddress" => {
                self.step = AuthStep::Email(parse_email_step(state));
            }
            "authorizationStateWaitEmailCode" => {
                self.step = AuthStep::EmailCode(parse_email_code_step(state));
            }
            "authorizationStateWaitPassword" => {
                let password = parse_password_step(state);
                self.last_password = Some(password.clone());
                let mid_recovery = matches!(
                    self.step,
                    AuthStep::RecoveryCode { .. } | AuthStep::RecoverPassword
                );
                if mid_recovery
                    && !password.recovery_email_address_pattern.is_empty()
                    && let AuthStep::RecoveryCode { email_pattern } = &mut self.step
                {
                    // Preserve the recovery sub-step, only back-filling the pattern
                    // if we entered recovery before the server reported it.
                    if email_pattern.is_empty() {
                        *email_pattern = password.recovery_email_address_pattern.clone();
                    }
                } else {
                    self.step = AuthStep::Password(password);
                }
            }
            "authorizationStateWaitOtherDeviceConfirmation" => {
                let link = str_at(state, "link").unwrap_or("").to_string();
                self.step = AuthStep::Qr { link };
            }
            "authorizationStateWaitRegistration" => {
                self.step = AuthStep::Registration(parse_registration_step(state));
            }
            "authorizationStateReady" => self.step = AuthStep::Ready,
            "authorizationStateLoggingOut" => self.step = AuthStep::LoggingOut,
            "authorizationStateClosing" => self.step = AuthStep::Closing,
            "authorizationStateClosed" => self.step = AuthStep::Closed,
            _ => self.step = AuthStep::Waiting,
        }
    }

    /// Reset the whole flow for a fresh sign-in: advance the epoch, drop any
    /// in-flight request, clear the step and error message, and un-arm log out.
    /// The lead calls this on auth loss / account switch / a new client.
    pub fn reset(&mut self) -> Vec<Command> {
        self.epoch = self.epoch.next();
        self.pending = None;
        self.step = AuthStep::Waiting;
        self.message = None;
        self.logout_armed = false;
        self.code_sent_at = None;
        self.code_timeout_seconds = 0;
        self.last_password = None;
        Vec::new()
    }

    /// The current epoch (advanced by [`reset`](AuthFlow::reset)).
    #[cfg(test)]
    #[must_use]
    pub fn epoch(&self) -> Epoch {
        self.epoch
    }

    /// The currently displayed step.
    #[must_use]
    pub fn step(&self) -> &AuthStep {
        &self.step
    }

    /// The user-visible message from the last correlated `error` reply, if any.
    #[must_use]
    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }

    /// Whether a correlated request is currently in flight.
    #[must_use]
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }

    /// Whether the log-out confirmation has been armed.
    #[must_use]
    pub fn logout_armed(&self) -> bool {
        self.logout_armed
    }

    // ---------------------------------------------------------- QR and phone

    /// Submit a phone number via `setAuthenticationPhoneNumber`. Validates the
    /// phone first; an invalid phone is a no-op. Must be called on the Phone step.
    pub fn submit_phone(&mut self, phone: &str) -> Vec<Command> {
        if !is_valid_phone_number(phone) {
            return Vec::new();
        }
        let Some(token) = self.begin(PendingKind::Auth) else {
            return Vec::new();
        };
        vec![Command::Send(
            json!({
                "@type": "setAuthenticationPhoneNumber",
                "@extra": token,
                "phone_number": phone.trim(),
                "settings": {"@type": "phoneNumberAuthenticationSettings"},
            })
            .to_string(),
        )]
    }

    /// Ask to log in by scanning a QR code (`requestQrCodeAuthentication`).
    /// `other_user_ids` is the list of user identifiers of other users currently
    /// using the application (may be empty).
    pub fn request_qr(&mut self, other_user_ids: &[i64]) -> Vec<Command> {
        let Some(token) = self.begin(PendingKind::Auth) else {
            return Vec::new();
        };
        let ids: Vec<Value> = other_user_ids.iter().map(|id| json!(id)).collect();
        vec![Command::Send(
            json!({
                "@type": "requestQrCodeAuthentication",
                "@extra": token,
                "other_user_ids": ids,
            })
            .to_string(),
        )]
    }

    /// Abandon QR login and show the phone entry again (local UI transition; no
    /// request is issued).
    pub fn back_to_phone(&mut self) {
        self.step = AuthStep::Phone;
    }

    // ------------------------------------------------------------------ code

    /// Check a login code (`checkAuthenticationCode`).
    pub fn submit_code(&mut self, code: &str) -> Vec<Command> {
        let Some(token) = self.begin(PendingKind::Auth) else {
            return Vec::new();
        };
        vec![Command::Send(
            json!({
                "@type": "checkAuthenticationCode",
                "@extra": token,
                "code": code,
            })
            .to_string(),
        )]
    }

    /// Arm / observe the resend countdown. Sets the anchor the first time the code
    /// step is rendered so the countdown can be computed from `now`. A no-op once
    /// armed (or off a code step).
    pub fn start_code_countdown(&mut self, now: Instant) {
        if self.code_sent_at.is_none()
            && self.code_timeout_seconds > 0
            && matches!(self.step, AuthStep::Code(_))
        {
            self.code_sent_at = Some(now);
        }
    }

    /// How long remains before a resend is allowed, if the countdown is running.
    /// `None` means there is no active countdown (resend may proceed immediately).
    #[must_use]
    pub fn code_resend_remaining(&self, now: Instant) -> Option<Duration> {
        if !matches!(self.step, AuthStep::Code(_)) {
            return None;
        }
        let sent = self.code_sent_at?;
        let timeout = Duration::from_secs(self.code_timeout_seconds.max(0) as u64);
        if timeout.is_zero() {
            return None;
        }
        let deadline = sent + timeout;
        (now < deadline).then(|| deadline - now)
    }

    /// Whether a resend may be issued right now.
    #[must_use]
    pub fn can_resend(&self, now: Instant) -> bool {
        self.code_resend_remaining(now).is_none()
    }

    /// Resend the login code (`resendAuthenticationCode`). Disallowed while the
    /// resend countdown runs, and a no-op when a request is already in flight.
    pub fn resend_code(&mut self, now: Instant) -> Vec<Command> {
        if !self.can_resend(now) {
            return Vec::new();
        }
        let Some(token) = self.begin(PendingKind::Auth) else {
            return Vec::new();
        };
        // A freshly sent code restarts the countdown.
        self.code_sent_at = None;
        vec![Command::Send(
            json!({
                "@type": "resendAuthenticationCode",
                "@extra": token,
                "reason": {"@type": "resendCodeReasonUserRequest"},
            })
            .to_string(),
        )]
    }

    // ------------------------------------------------------------------ email

    /// Submit an email address (`setAuthenticationEmailAddress`).
    pub fn submit_email(&mut self, email: &str) -> Vec<Command> {
        let Some(token) = self.begin(PendingKind::Auth) else {
            return Vec::new();
        };
        vec![Command::Send(
            json!({
                "@type": "setAuthenticationEmailAddress",
                "@extra": token,
                "email_address": email,
            })
            .to_string(),
        )]
    }

    /// Check an email code (`checkAuthenticationEmailCode`).
    pub fn submit_email_code(&mut self, code: &str) -> Vec<Command> {
        let Some(token) = self.begin(PendingKind::Auth) else {
            return Vec::new();
        };
        vec![Command::Send(
            json!({
                "@type": "checkAuthenticationEmailCode",
                "@extra": token,
                "code": {"@type": "emailAddressAuthenticationCode", "code": code},
            })
            .to_string(),
        )]
    }

    // --------------------------------------------------------------- password

    /// Check the 2-step password (`checkAuthenticationPassword`).
    pub fn submit_password(&mut self, password: &str) -> Vec<Command> {
        let Some(token) = self.begin(PendingKind::Auth) else {
            return Vec::new();
        };
        vec![Command::Send(
            json!({
                "@type": "checkAuthenticationPassword",
                "@extra": token,
                "password": password,
            })
            .to_string(),
        )]
    }

    /// Ask for a 2-step recovery code (`requestAuthenticationPasswordRecovery`).
    ///
    /// The displayed step stays on [`AuthStep::Password`] until TDLib confirms; only a
    /// correlated `ok` moves the flow to [`AuthStep::RecoveryCode`], while an `error`
    /// leaves the user on the password step with the safe message shown (and the request
    /// cleared, so a retry is possible). The recovery email pattern is captured from the
    /// most recent `authorizationStateWaitPassword` so the confirmed step carries it.
    pub fn request_recovery(&mut self) -> Vec<Command> {
        let Some(token) = self.begin(PendingKind::RecoveryRequest) else {
            return Vec::new();
        };
        vec![Command::Send(
            json!({
                "@type": "requestAuthenticationPasswordRecovery",
                "@extra": token,
            })
            .to_string(),
        )]
    }

    /// Leave the recovery sub-flow and return to the password step (no request is
    /// issued; the password step is reconstructed from the last
    /// `authorizationStateWaitPassword` payload).
    pub fn back_to_password(&mut self) {
        if let Some(password) = self.last_password.clone() {
            self.step = AuthStep::Password(password);
        }
        self.message = None;
    }

    /// Check a 2-step recovery code (`checkAuthenticationPasswordRecoveryCode`).
    /// The correlated `ok` reply is what moves the step to
    /// [`AuthStep::RecoverPassword`] (see [`on_reply`](AuthFlow::on_reply)).
    pub fn submit_recovery_code(&mut self, recovery_code: &str) -> Vec<Command> {
        let Some(token) = self.begin(PendingKind::RecoveryCheck) else {
            return Vec::new();
        };
        vec![Command::Send(
            json!({
                "@type": "checkAuthenticationPasswordRecoveryCode",
                "@extra": token,
                "recovery_code": recovery_code,
            })
            .to_string(),
        )]
    }

    /// Recover the 2-step password (`recoverAuthenticationPassword`). `new_password`
    /// may be empty to remove the password entirely.
    pub fn recover_password(
        &mut self,
        recovery_code: &str,
        new_password: &str,
        new_hint: &str,
    ) -> Vec<Command> {
        let Some(token) = self.begin(PendingKind::Auth) else {
            return Vec::new();
        };
        vec![Command::Send(
            json!({
                "@type": "recoverAuthenticationPassword",
                "@extra": token,
                "recovery_code": recovery_code,
                "new_password": new_password,
                "new_hint": new_hint,
            })
            .to_string(),
        )]
    }

    // ------------------------------------------------------------ registration

    /// Finish registration (`registerUser`) only after the user explicitly accepts
    /// the ToS; with `accept_tos == false` this is a no-op (no request is issued).
    pub fn register(
        &mut self,
        first_name: &str,
        last_name: &str,
        disable_notification: bool,
        accept_tos: bool,
    ) -> Vec<Command> {
        if !accept_tos {
            return Vec::new();
        }
        let Some(token) = self.begin(PendingKind::Auth) else {
            return Vec::new();
        };
        vec![Command::Send(
            json!({
                "@type": "registerUser",
                "@extra": token,
                "first_name": first_name,
                "last_name": last_name,
                "disable_notification": disable_notification,
            })
            .to_string(),
        )]
    }

    // --------------------------------------------------------------- log out

    /// Arm the log-out confirmation (no request is issued until
    /// [`confirm_log_out`](AuthFlow::confirm_log_out)).
    pub fn request_log_out(&mut self) -> Vec<Command> {
        if self.busy() {
            return Vec::new();
        }
        self.logout_armed = true;
        Vec::new()
    }

    /// Issue the `logOut` request, but only if the confirmation was armed.
    pub fn confirm_log_out(&mut self) -> Vec<Command> {
        if !self.logout_armed {
            return Vec::new();
        }
        let Some(token) = self.begin(PendingKind::Auth) else {
            return Vec::new();
        };
        self.logout_armed = false;
        vec![Command::Send(
            json!({
                "@type": "logOut",
                "@extra": token,
            })
            .to_string(),
        )]
    }

    /// Cancel an armed log-out confirmation.
    pub fn cancel_log_out(&mut self) -> Vec<Command> {
        self.logout_armed = false;
        Vec::new()
    }

    // ---------------------------------------------------------- reply routing

    /// Route a raw correlated TDLib reply into the flow. Applies only when the
    /// `@extra` is one of our `fzau` tokens, matches the single in-flight request,
    /// and was recorded under the current auth epoch; anything else is dropped.
    /// A correlated `error` becomes the user-visible [`message`](AuthFlow::message)
    /// (with the error code and text, never echoing the typed secret); an `ok` for
    /// the recovery-code check advances to the new-password step.
    pub fn on_reply(&mut self, reply: &Value) -> Vec<Command> {
        let Some(extra) = reply.get("@extra").and_then(Value::as_str) else {
            return Vec::new();
        };
        if !is_auth_flow_extra(extra) {
            return Vec::new();
        }
        let Some(pending) = self.pending.clone() else {
            return Vec::new();
        };
        if pending.token != extra {
            return Vec::new(); // superseded by a newer request
        }
        if pending.epoch != self.epoch {
            return Vec::new(); // recorded under an older epoch
        }
        self.pending = None;
        match (type_str(reply).unwrap_or(""), pending.kind) {
            ("error", _) => {
                // Never echo the raw TDLib message (it can carry a typed secret or a
                // cryptic server string). Keep the numeric code and pass through only
                // a fixed allowlist of known codes, mapped to friendly wording.
                let code = i64_at(reply, "code").unwrap_or(0);
                let text = str_at(reply, "message").unwrap_or("Unknown error");
                self.message = Some(format!("Error {code}: {}", friendly_error_detail(text)));
            }
            ("ok", PendingKind::RecoveryRequest) => {
                // The recovery email was sent: only now enter the recovery-code step,
                // carrying the last known email pattern.
                let pattern = self
                    .last_password
                    .as_ref()
                    .map(|p| p.recovery_email_address_pattern.clone())
                    .unwrap_or_default();
                self.step = AuthStep::RecoveryCode {
                    email_pattern: pattern,
                };
                self.message = None;
            }
            ("ok", PendingKind::RecoveryCheck) => {
                self.step = AuthStep::RecoverPassword;
                self.message = None;
            }
            ("ok", PendingKind::Auth) => {
                self.message = None;
            }
            _ => {}
        }
        Vec::new()
    }

    // ------------------------------------------------------------- internals

    /// Begin a correlated request if none is in flight; returns the fresh token, or
    /// `None` (a no-op) when one is already pending.
    fn begin(&mut self, kind: PendingKind) -> Option<String> {
        if self.pending.is_some() {
            return None;
        }
        let token = format!("{TOKEN_PREFIX}{:x}", self.next_token);
        self.next_token += 1;
        self.pending = Some(Pending {
            token: token.clone(),
            kind,
            epoch: self.epoch,
        });
        Some(token)
    }

    /// Build a QR module grid for the given login link, or `None` if the link won't
    /// encode (a QR render failure is never fatal — the UI falls back to a caption).
    #[must_use]
    pub fn qr_grid(&self, link: &str) -> Option<QrGrid> {
        build_qr(link, self.cfg.qr_quiet_zone)
    }
}

// ------------------------------------------------------------- json/tl helpers

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}

fn str_at<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn i32_at(v: &Value, key: &str) -> Option<i32> {
    v.get(key)
        .and_then(Value::as_i64)
        .and_then(|x| x.try_into().ok())
}

fn i64_at(v: &Value, key: &str) -> Option<i64> {
    v.get(key).and_then(Value::as_i64)
}

fn bool_at(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// Parse a `authenticationCodeInfo` object into a [`CodeStep`]; unknown delivery
/// types degrade to [`CodeDelivery::Unknown`].
fn parse_code_step(state: &Value) -> CodeStep {
    let info = state.get("code_info");
    let phone_number = info
        .and_then(|c| str_at(c, "phone_number"))
        .unwrap_or("")
        .to_string();
    let delivery = parse_delivery(info.and_then(|c| c.get("type")));
    let next_type = info
        .and_then(|c| c.get("next_type"))
        .filter(|v| !v.is_null())
        .map(|v| parse_delivery(Some(v)));
    let timeout_seconds = info.and_then(|c| i32_at(c, "timeout")).unwrap_or(0);
    CodeStep {
        phone_number,
        delivery,
        next_type,
        timeout_seconds,
    }
}

fn parse_delivery(v: Option<&Value>) -> CodeDelivery {
    let Some(v) = v else {
        return CodeDelivery::Unknown {
            type_name: String::new(),
        };
    };
    match type_str(v).unwrap_or("") {
        "authenticationCodeTypeTelegramMessage" => CodeDelivery::TelegramMessage {
            length: i32_at(v, "length").unwrap_or(0),
        },
        "authenticationCodeTypeSms" => CodeDelivery::Sms {
            length: i32_at(v, "length").unwrap_or(0),
        },
        "authenticationCodeTypeSmsWord" => CodeDelivery::SmsWord {
            first_letter: str_at(v, "first_letter").unwrap_or("").to_string(),
        },
        "authenticationCodeTypeSmsPhrase" => CodeDelivery::SmsPhrase {
            first_word: str_at(v, "first_word").unwrap_or("").to_string(),
        },
        "authenticationCodeTypeCall" => CodeDelivery::Call {
            length: i32_at(v, "length").unwrap_or(0),
        },
        "authenticationCodeTypeFlashCall" => CodeDelivery::FlashCall {
            pattern: str_at(v, "pattern").unwrap_or("").to_string(),
        },
        "authenticationCodeTypeMissedCall" => CodeDelivery::MissedCall {
            phone_number_prefix: str_at(v, "phone_number_prefix").unwrap_or("").to_string(),
            length: i32_at(v, "length").unwrap_or(0),
        },
        "authenticationCodeTypeFragment" => CodeDelivery::Fragment {
            url: str_at(v, "url").unwrap_or("").to_string(),
            length: i32_at(v, "length").unwrap_or(0),
        },
        "authenticationCodeTypeFirebaseAndroid" => CodeDelivery::FirebaseAndroid {
            length: i32_at(v, "length").unwrap_or(0),
        },
        "authenticationCodeTypeFirebaseIos" => CodeDelivery::FirebaseIos {
            push_timeout: i32_at(v, "push_timeout").unwrap_or(0),
            length: i32_at(v, "length").unwrap_or(0),
        },
        ty => CodeDelivery::Unknown {
            type_name: ty.to_string(),
        },
    }
}

fn parse_email_step(state: &Value) -> EmailStep {
    EmailStep {
        allow_apple_id: bool_at(state, "allow_apple_id"),
        allow_google_id: bool_at(state, "allow_google_id"),
    }
}

fn parse_email_code_step(state: &Value) -> EmailCodeStep {
    let code_info = state.get("code_info");
    EmailCodeStep {
        allow_apple_id: bool_at(state, "allow_apple_id"),
        allow_google_id: bool_at(state, "allow_google_id"),
        email_pattern: code_info
            .and_then(|c| str_at(c, "email_address_pattern"))
            .unwrap_or("")
            .to_string(),
        length: code_info.and_then(|c| i32_at(c, "length")).unwrap_or(0),
    }
}

fn parse_password_step(state: &Value) -> PasswordStep {
    PasswordStep {
        password_hint: str_at(state, "password_hint").unwrap_or("").to_string(),
        has_recovery_email_address: bool_at(state, "has_recovery_email_address"),
        has_passport_data: bool_at(state, "has_passport_data"),
        recovery_email_address_pattern: str_at(state, "recovery_email_address_pattern")
            .unwrap_or("")
            .to_string(),
    }
}

fn parse_registration_step(state: &Value) -> RegistrationStep {
    let tos = state.get("terms_of_service");
    RegistrationStep {
        terms_text: tos
            .and_then(|t| t.get("text"))
            .and_then(|t| str_at(t, "text"))
            .unwrap_or("")
            .to_string(),
        min_user_age: tos.and_then(|t| i32_at(t, "min_user_age")).unwrap_or(0),
    }
}

/// Validate a phone number: only digits and the separators ``, `+`, `-`, `(`, `)`
/// are allowed, and it must contain 5-20 digits.
#[must_use]
pub fn is_valid_phone_number(phone: &str) -> bool {
    let phone = phone.trim();
    if phone.is_empty() {
        return false;
    }
    let mut digits = 0usize;
    for c in phone.chars() {
        match c {
            '0'..='9' => digits += 1,
            ' ' | '+' | '-' | '(' | ')' => {}
            _ => return false,
        }
    }
    (5..=20).contains(&digits)
}

/// A rendered QR module grid (without the quiet zone), ready to draw. `width` is
/// the number of modules per side; the drawn side length is `width + 2 * quiet`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrGrid {
    /// Number of modules per side of the code itself.
    pub width: usize,
    /// Quiet zone width, in modules (drawn as a light border).
    pub quiet: usize,
    /// Row-major booleans of `width * width` cells (`true` = dark).
    cells: Vec<bool>,
}

impl QrGrid {
    /// Whether the module at `(row, col)` (code coordinates, no quiet zone) is dark.
    #[must_use]
    pub fn is_dark(&self, row: usize, col: usize) -> bool {
        self.cells[row * self.width + col]
    }

    /// Total side length including the quiet zone, in modules.
    #[must_use]
    pub fn side(&self) -> usize {
        self.width + 2 * self.quiet
    }
}

/// Encode a login link into a [`QrGrid`]. Returns `None` when the link cannot be
/// encoded (e.g. too long for a QR version).
#[must_use]
pub fn build_qr(link: &str, quiet_zone: usize) -> Option<QrGrid> {
    let qr = qrcode::QrCode::new(link.as_bytes()).ok()?;
    let width = qr.width();
    let cells: Vec<bool> = qr
        .to_colors()
        .into_iter()
        .map(|color| color == qrcode::Color::Dark)
        .collect();
    Some(QrGrid {
        width,
        quiet: quiet_zone,
        cells,
    })
}

// ---------------------------------------------------------------------- render

/// Render the current sign-in step and collect the next commands. This is the only
/// place an `Instant::now()` is taken (for the resend countdown / repaint loop);
/// all countdown logic takes `Instant` parameters and stays testable.
///
/// * `flow`  — the sign-in controller (mutated only via its action methods and the
///   countdown arming).
/// * `state` — host-owned ephemeral form state (may be mutated by user input and
///   is cleared after a secret is sent).
pub fn show(
    ui: &mut egui::Ui,
    flow: &mut AuthFlow,
    state: &mut AuthUiState,
    streamer: bool,
) -> Vec<Command> {
    show_inner(ui, flow, state, &mut Vec::new(), streamer)
}

fn show_inner(
    ui: &mut egui::Ui,
    flow: &mut AuthFlow,
    state: &mut AuthUiState,
    rects: &mut Vec<egui::Rect>,
    streamer: bool,
) -> Vec<Command> {
    let now = Instant::now();
    let mut commands: Vec<Command> = Vec::new();

    if let Some(message) = flow.message().map(str::to_string) {
        ui.colored_label(egui::Color32::from_rgb(220, 90, 90), message);
        ui.separator();
    }

    match flow.step().clone() {
        AuthStep::Waiting => {
            ui.label("Connecting…");
        }
        AuthStep::Phone => phone_ui(ui, flow, state, &mut commands, rects),
        AuthStep::Code(step) => code_ui(ui, flow, state, &mut commands, rects, now, step, streamer),
        AuthStep::Email(step) => email_ui(ui, flow, state, &mut commands, rects, step),
        AuthStep::EmailCode(step) => email_code_ui(ui, flow, state, &mut commands, rects, step),
        AuthStep::Password(step) => password_ui(ui, flow, state, &mut commands, rects, step),
        AuthStep::Qr { link } => qr_ui(ui, flow, rects, link),
        AuthStep::Registration(step) => {
            registration_ui(ui, flow, state, &mut commands, rects, step);
        }
        AuthStep::RecoveryCode { email_pattern } => {
            recovery_code_ui(ui, flow, state, &mut commands, rects, email_pattern);
        }
        AuthStep::RecoverPassword => recover_password_ui(ui, flow, state, &mut commands, rects),
        AuthStep::LoggingOut => {
            ui.label("Logging out…");
        }
        AuthStep::Closing => {
            ui.label("Closing…");
        }
        AuthStep::Closed => {
            ui.label("Signed out.");
        }
        AuthStep::Ready => {
            ui.label(egui::RichText::new("Signed in.").strong());
            render_logout(ui, flow, &mut commands, rects);
        }
    }

    commands
}

fn record(rect: egui::Rect, rects: &mut Vec<egui::Rect>) {
    rects.push(rect);
}

/// Clear a TextEdit's undo history for the widget with `id`. Call after a credential
/// field is submitted (or reset) so the just-typed secret cannot be reverted by an
/// accidental undo, and so the next login starts with an empty undo stack.
fn clear_textedit_undo(ui: &egui::Ui, id: egui::Id) {
    if let Some(mut state) = egui::text_edit::TextEditState::load(ui.ctx(), id) {
        state.set_undoer(Default::default());
        state.store(ui.ctx(), id);
    }
}

fn phone_ui(
    ui: &mut egui::Ui,
    flow: &mut AuthFlow,
    state: &mut AuthUiState,
    commands: &mut Vec<Command>,
    rects: &mut Vec<egui::Rect>,
) {
    ui.heading("Sign in");
    ui.label(egui::RichText::new("Enter your phone number.").weak());
    ui.add(
        egui::TextEdit::singleline(&mut state.phone)
            .hint_text("+1 555 000 1234")
            .desired_width(220.0),
    );

    let valid = is_valid_phone_number(&state.phone);
    let busy = flow.busy();

    ui.horizontal(|ui| {
        let next = ui.add_enabled(valid && !busy, egui::Button::new("Next"));
        record(next.rect, rects);
        if next.clicked() {
            commands.extend(flow.submit_phone(&state.phone));
        }
        let qr = ui.add_enabled(!busy, egui::Button::new("Log in by QR code"));
        record(qr.rect, rects);
        if qr.clicked() {
            commands.extend(flow.request_qr(&[]));
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn code_ui(
    ui: &mut egui::Ui,
    flow: &mut AuthFlow,
    state: &mut AuthUiState,
    commands: &mut Vec<Command>,
    rects: &mut Vec<egui::Rect>,
    now: Instant,
    step: CodeStep,
    streamer: bool,
) {
    flow.start_code_countdown(now);
    ui.heading("Enter the code");
    // In streamer mode the phone the code was sent to is masked.
    let sent_to = if streamer {
        crate::telegram::streamer::mask_phone(&step.phone_number)
    } else {
        step.phone_number.clone()
    };
    ui.label(egui::RichText::new(format!("Sent to {sent_to}.")).weak());
    ui.label(format!("Delivery: {}", step.delivery.label()));
    if let Some(next) = &step.next_type {
        ui.label(egui::RichText::new(format!("Or try: {}.", next.label())).weak());
    }

    ui.horizontal(|ui| {
        ui.add(
            egui::TextEdit::singleline(state.code.text_mut())
                .id(egui::Id::new("fzau-code"))
                .hint_text("Code")
                .desired_width(140.0),
        );
        let busy = flow.busy();
        let next_btn = ui.add_enabled(!state.code.is_empty() && !busy, egui::Button::new("Next"));
        record(next_btn.rect, rects);
        if next_btn.clicked() {
            let code = state.code.take().unwrap_or_default();
            clear_textedit_undo(ui, egui::Id::new("fzau-code"));
            commands.extend(flow.submit_code(&code));
        }
    });

    // Resend countdown (the server timeout gates the resend button).
    if let Some(remaining) = flow.code_resend_remaining(now) {
        let secs = remaining.as_secs().max(1);
        ui.label(egui::RichText::new(format!("Resend in {secs}s")).weak());
        ui.ctx()
            .request_repaint_after(remaining.min(Duration::from_secs(1)));
    }
    let busy = flow.busy();
    let resend = ui.add_enabled(
        flow.can_resend(now) && !busy,
        egui::Button::new("Resend code"),
    );
    record(resend.rect, rects);
    if resend.clicked() {
        commands.extend(flow.resend_code(now));
    }
}

fn email_ui(
    ui: &mut egui::Ui,
    flow: &mut AuthFlow,
    state: &mut AuthUiState,
    commands: &mut Vec<Command>,
    rects: &mut Vec<egui::Rect>,
    step: EmailStep,
) {
    ui.heading("Email verification");
    ui.label(egui::RichText::new("Enter your email address.").weak());
    ui.add(
        egui::TextEdit::singleline(&mut state.email_address)
            .hint_text("you@example.com")
            .desired_width(220.0),
    );
    let valid = state.email_address.contains('@') && !state.email_address.trim().is_empty();
    let busy = flow.busy();
    let next = ui.add_enabled(valid && !busy, egui::Button::new("Next"));
    record(next.rect, rects);
    if next.clicked() {
        commands.extend(flow.submit_email(state.email_address.trim()));
    }
    let _ = step; // Apple/Google id allow flags are displayed, not acted on here.
}

fn email_code_ui(
    ui: &mut egui::Ui,
    flow: &mut AuthFlow,
    state: &mut AuthUiState,
    commands: &mut Vec<Command>,
    rects: &mut Vec<egui::Rect>,
    step: EmailCodeStep,
) {
    ui.heading("Enter the email code");
    ui.label(egui::RichText::new(format!("Sent to {}.", step.email_pattern)).weak());
    ui.horizontal(|ui| {
        ui.add(
            egui::TextEdit::singleline(state.email_code.text_mut())
                .id(egui::Id::new("fzau-email-code"))
                .hint_text("Email code")
                .desired_width(140.0),
        );
        let busy = flow.busy();
        let next = ui.add_enabled(
            !state.email_code.is_empty() && !busy,
            egui::Button::new("Next"),
        );
        record(next.rect, rects);
        if next.clicked() {
            let code = state.email_code.take().unwrap_or_default();
            clear_textedit_undo(ui, egui::Id::new("fzau-email-code"));
            commands.extend(flow.submit_email_code(&code));
        }
    });
}

fn password_ui(
    ui: &mut egui::Ui,
    flow: &mut AuthFlow,
    state: &mut AuthUiState,
    commands: &mut Vec<Command>,
    rects: &mut Vec<egui::Rect>,
    step: PasswordStep,
) {
    ui.heading("Two-step verification");
    if !step.password_hint.is_empty() {
        ui.label(egui::RichText::new(format!("Hint: {}", step.password_hint)).weak());
    }
    ui.add(
        egui::TextEdit::singleline(state.password.text_mut())
            .id(egui::Id::new("fzau-password"))
            .password(true)
            .hint_text("Password")
            .desired_width(200.0),
    );
    let busy = flow.busy();
    let sign_in = ui.add_enabled(
        !state.password.is_empty() && !busy,
        egui::Button::new("Sign in"),
    );
    record(sign_in.rect, rects);
    if sign_in.clicked() {
        let password = state.password.take().unwrap_or_default();
        clear_textedit_undo(ui, egui::Id::new("fzau-password"));
        commands.extend(flow.submit_password(&password));
    }
    if step.has_recovery_email_address {
        let forgot = ui.add_enabled(!flow.busy(), egui::Button::new("Forgot password"));
        record(forgot.rect, rects);
        if forgot.clicked() {
            commands.extend(flow.request_recovery());
        }
    }
}

fn qr_ui(ui: &mut egui::Ui, flow: &mut AuthFlow, rects: &mut Vec<egui::Rect>, link: String) {
    ui.heading("Scan the QR code");
    let size = 220.0;
    match flow.qr_grid(&link) {
        Some(grid) => draw_qr(ui, &grid, size),
        None => {
            ui.label("Scan the QR code with another device.");
        }
    }
    ui.label(egui::RichText::new("Sign in on another logged-in device").weak());
    let busy = flow.busy();
    let back = ui.add_enabled(!busy, egui::Button::new("Use phone number"));
    record(back.rect, rects);
    if back.clicked() {
        flow.back_to_phone();
    }
}

fn draw_qr(ui: &mut egui::Ui, grid: &QrGrid, size: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    let painter = ui.painter();
    // Quiet zone background.
    painter.rect_filled(rect, 0.0, egui::Color32::WHITE);
    let total = grid.side() as f32;
    let module = rect.width() / total;
    for row in 0..grid.width {
        for col in 0..grid.width {
            if grid.is_dark(row, col) {
                let x = rect.left() + (row as f32 + grid.quiet as f32) * module;
                let y = rect.top() + (col as f32 + grid.quiet as f32) * module;
                let cell = egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(module, module));
                painter.rect_filled(cell, 0.0, egui::Color32::BLACK);
            }
        }
    }
}

fn registration_ui(
    ui: &mut egui::Ui,
    flow: &mut AuthFlow,
    state: &mut AuthUiState,
    commands: &mut Vec<Command>,
    rects: &mut Vec<egui::Rect>,
    step: RegistrationStep,
) {
    ui.heading("Finish signing up");
    ui.label(&step.terms_text);
    if step.min_user_age > 0 {
        ui.label(
            egui::RichText::new(format!(
                "You must be at least {} years old.",
                step.min_user_age
            ))
            .weak(),
        );
    }
    ui.checkbox(&mut state.accept_tos, "I accept the Terms of Service");
    ui.add(
        egui::TextEdit::singleline(&mut state.first_name)
            .hint_text("First name")
            .desired_width(180.0),
    );
    ui.add(
        egui::TextEdit::singleline(&mut state.last_name)
            .hint_text("Last name")
            .desired_width(180.0),
    );
    let can = state.accept_tos && !state.first_name.trim().is_empty() && !flow.busy();
    let next = ui.add_enabled(can, egui::Button::new("Sign up"));
    record(next.rect, rects);
    if next.clicked() {
        commands.extend(flow.register(
            state.first_name.trim(),
            state.last_name.trim(),
            false,
            state.accept_tos,
        ));
    }
}

fn recovery_code_ui(
    ui: &mut egui::Ui,
    flow: &mut AuthFlow,
    state: &mut AuthUiState,
    commands: &mut Vec<Command>,
    rects: &mut Vec<egui::Rect>,
    email_pattern: String,
) {
    ui.heading("Recover password");
    if !email_pattern.is_empty() {
        ui.label(egui::RichText::new(format!("We sent a code to {email_pattern}.")).weak());
    }
    ui.horizontal(|ui| {
        ui.add(
            egui::TextEdit::singleline(state.recovery_code.text_mut())
                .id(egui::Id::new("fzau-recovery-code"))
                .hint_text("Recovery code")
                .desired_width(160.0),
        );
        let busy = flow.busy();
        let next = ui.add_enabled(
            !state.recovery_code.is_empty() && !busy,
            egui::Button::new("Check code"),
        );
        record(next.rect, rects);
        if next.clicked() {
            let code = state.recovery_code.as_str().unwrap_or("").to_string();
            clear_textedit_undo(ui, egui::Id::new("fzau-recovery-code"));
            commands.extend(flow.submit_recovery_code(&code));
        }
    });
    let back = ui.add_enabled(!flow.busy(), egui::Button::new("Back to password"));
    record(back.rect, rects);
    if back.clicked() {
        flow.back_to_password();
    }
}

fn recover_password_ui(
    ui: &mut egui::Ui,
    flow: &mut AuthFlow,
    state: &mut AuthUiState,
    commands: &mut Vec<Command>,
    rects: &mut Vec<egui::Rect>,
) {
    ui.heading("Set a new password");
    ui.add(
        egui::TextEdit::singleline(state.new_password.text_mut())
            .id(egui::Id::new("fzau-new-password"))
            .password(true)
            .hint_text("New password (leave empty to remove)")
            .desired_width(240.0),
    );
    ui.add(
        egui::TextEdit::singleline(&mut state.new_hint)
            .hint_text("Hint (optional)")
            .desired_width(240.0),
    );
    let busy = flow.busy();
    let set = ui.add_enabled(
        !state.recovery_code.is_empty() && !busy,
        egui::Button::new("Set password"),
    );
    record(set.rect, rects);
    if set.clicked() {
        let recovery_code = state.recovery_code.as_str().unwrap_or("").to_string();
        let new_password = state.new_password.take().unwrap_or_default();
        clear_textedit_undo(ui, egui::Id::new("fzau-new-password"));
        let new_hint = std::mem::take(&mut state.new_hint);
        commands.extend(flow.recover_password(&recovery_code, &new_password, &new_hint));
    }
    let back = ui.add_enabled(!flow.busy(), egui::Button::new("Back to password"));
    record(back.rect, rects);
    if back.clicked() {
        flow.back_to_password();
    }
}

fn render_logout(
    ui: &mut egui::Ui,
    flow: &mut AuthFlow,
    commands: &mut Vec<Command>,
    rects: &mut Vec<egui::Rect>,
) {
    if flow.logout_armed() {
        ui.horizontal(|ui| {
            let confirm = ui.button("Confirm log out");
            record(confirm.rect, rects);
            if confirm.clicked() {
                commands.extend(flow.confirm_log_out());
            }
            let cancel = ui.button("Cancel");
            record(cancel.rect, rects);
            if cancel.clicked() {
                commands.extend(flow.cancel_log_out());
            }
        });
    } else {
        let logout = ui.button("Log out");
        record(logout.rect, rects);
        if logout.clicked() {
            commands.extend(flow.request_log_out());
        }
    }
}

// ------------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;

    fn controller() -> AuthFlow {
        AuthFlow::new(Config::default())
    }

    fn raw(cmds: &[Command]) -> &str {
        match &cmds[0] {
            Command::Send(s) => s,
        }
    }

    fn as_value(cmds: &[Command]) -> Value {
        serde_json::from_str(raw(cmds)).expect("command must be valid JSON")
    }

    fn extra_of(cmds: &[Command]) -> String {
        as_value(cmds)["@extra"]
            .as_str()
            .expect("must have @extra")
            .to_string()
    }

    fn state_wait_code() -> Value {
        json!({
            "@type": "authorizationStateWaitCode",
            "code_info": {
                "@type": "authenticationCodeInfo",
                "phone_number": "+15551234567",
                "type": {"@type": "authenticationCodeTypeSms", "length": 5},
                "next_type": {"@type": "authenticationCodeTypeCall", "length": 6},
                "timeout": 60,
            }
        })
    }

    fn ok_reply(extra: &str) -> Value {
        json!({"@type": "ok", "@extra": extra})
    }

    fn error_reply(extra: &str, code: i64, message: &str) -> Value {
        json!({"@type": "error", "@extra": extra, "code": code, "message": message})
    }

    fn wait_password(pattern: &str) -> Value {
        json!({
            "@type": "authorizationStateWaitPassword",
            "password_hint": "hint",
            "has_recovery_email_address": !pattern.is_empty(),
            "has_passport_data": false,
            "recovery_email_address_pattern": pattern,
        })
    }

    // ------------------------------------------------------------- state map

    #[test]
    fn maps_wait_phone_number_to_phone() {
        let mut f = controller();
        f.on_state(&json!({"@type": "authorizationStateWaitPhoneNumber"}));
        assert_eq!(f.step(), &AuthStep::Phone);
    }

    #[test]
    fn maps_wait_code_with_delivery_and_next_type() {
        let mut f = controller();
        f.on_state(&state_wait_code());
        let AuthStep::Code(step) = f.step() else {
            panic!("expected Code step");
        };
        assert_eq!(step.phone_number, "+15551234567");
        assert_eq!(step.delivery, CodeDelivery::Sms { length: 5 });
        assert_eq!(step.next_type, Some(CodeDelivery::Call { length: 6 }));
        assert_eq!(step.timeout_seconds, 60);
    }

    #[test]
    fn maps_every_code_delivery_type() {
        let cases = [
            (
                json!({"@type": "authenticationCodeTypeTelegramMessage", "length": 4}),
                CodeDelivery::TelegramMessage { length: 4 },
            ),
            (
                json!({"@type": "authenticationCodeTypeSms", "length": 5}),
                CodeDelivery::Sms { length: 5 },
            ),
            (
                json!({"@type": "authenticationCodeTypeSmsWord", "first_letter": "a"}),
                CodeDelivery::SmsWord {
                    first_letter: "a".into(),
                },
            ),
            (
                json!({"@type": "authenticationCodeTypeSmsPhrase", "first_word": "alpha"}),
                CodeDelivery::SmsPhrase {
                    first_word: "alpha".into(),
                },
            ),
            (
                json!({"@type": "authenticationCodeTypeCall", "length": 6}),
                CodeDelivery::Call { length: 6 },
            ),
            (
                json!({"@type": "authenticationCodeTypeFlashCall", "pattern": "+1"}),
                CodeDelivery::FlashCall {
                    pattern: "+1".into(),
                },
            ),
            (
                json!({"@type": "authenticationCodeTypeMissedCall", "phone_number_prefix": "+1", "length": 3}),
                CodeDelivery::MissedCall {
                    phone_number_prefix: "+1".into(),
                    length: 3,
                },
            ),
            (
                json!({"@type": "authenticationCodeTypeFragment", "url": "https://fragment.com", "length": 4}),
                CodeDelivery::Fragment {
                    url: "https://fragment.com".into(),
                    length: 4,
                },
            ),
            (
                json!({"@type": "authenticationCodeTypeFirebaseAndroid", "length": 7}),
                CodeDelivery::FirebaseAndroid { length: 7 },
            ),
            (
                json!({"@type": "authenticationCodeTypeFirebaseIos", "receipt": "r", "push_timeout": 5, "length": 8}),
                CodeDelivery::FirebaseIos {
                    push_timeout: 5,
                    length: 8,
                },
            ),
        ];
        for (obj, expected) in cases {
            let f = controller();
            let parsed = parse_delivery(Some(&obj));
            assert_eq!(parsed, expected);
            let _ = f;
        }
    }

    #[test]
    fn maps_wait_email_address_step() {
        let mut f = controller();
        f.on_state(&json!({
            "@type": "authorizationStateWaitEmailAddress",
            "allow_apple_id": true,
            "allow_google_id": false,
        }));
        assert_eq!(
            f.step(),
            &AuthStep::Email(EmailStep {
                allow_apple_id: true,
                allow_google_id: false
            })
        );
    }

    #[test]
    fn maps_wait_email_code_step() {
        let mut f = controller();
        f.on_state(&json!({
            "@type": "authorizationStateWaitEmailCode",
            "allow_apple_id": false,
            "allow_google_id": true,
            "code_info": {"@type": "emailAddressAuthenticationCodeInfo", "email_address_pattern": "a***@e.com", "length": 6},
        }));
        assert_eq!(
            f.step(),
            &AuthStep::EmailCode(EmailCodeStep {
                allow_apple_id: false,
                allow_google_id: true,
                email_pattern: "a***@e.com".into(),
                length: 6,
            })
        );
    }

    #[test]
    fn maps_wait_password_step() {
        let mut f = controller();
        f.on_state(&json!({
            "@type": "authorizationStateWaitPassword",
            "password_hint": "pet",
            "has_recovery_email_address": true,
            "has_passport_data": true,
            "recovery_email_address_pattern": "a***@e.com",
        }));
        assert_eq!(
            f.step(),
            &AuthStep::Password(PasswordStep {
                password_hint: "pet".into(),
                has_recovery_email_address: true,
                has_passport_data: true,
                recovery_email_address_pattern: "a***@e.com".into(),
            })
        );
    }

    #[test]
    fn maps_wait_other_device_to_qr_with_link() {
        let mut f = controller();
        f.on_state(&json!({"@type": "authorizationStateWaitOtherDeviceConfirmation", "link": "tg://login?token=abc"}));
        assert_eq!(
            f.step(),
            &AuthStep::Qr {
                link: "tg://login?token=abc".into()
            }
        );
    }

    #[test]
    fn maps_wait_registration_to_tos() {
        let mut f = controller();
        f.on_state(&json!({
            "@type": "authorizationStateWaitRegistration",
            "terms_of_service": {
                "@type": "termsOfService",
                "text": {"@type": "formattedText", "text": "Please agree", "entities": []},
                "min_user_age": 16,
                "show_popup": true,
            }
        }));
        assert_eq!(
            f.step(),
            &AuthStep::Registration(RegistrationStep {
                terms_text: "Please agree".into(),
                min_user_age: 16
            })
        );
    }

    #[test]
    fn maps_ready_logging_out_closing_closed_and_unknown() {
        let cases = [
            (json!({"@type": "authorizationStateReady"}), AuthStep::Ready),
            (
                json!({"@type": "authorizationStateLoggingOut"}),
                AuthStep::LoggingOut,
            ),
            (
                json!({"@type": "authorizationStateClosing"}),
                AuthStep::Closing,
            ),
            (
                json!({"@type": "authorizationStateClosed"}),
                AuthStep::Closed,
            ),
            (
                json!({"@type": "authorizationStateWaitTdlibParameters"}),
                AuthStep::Waiting,
            ),
            (json!({"@type": "somethingElse"}), AuthStep::Waiting),
        ];
        for (state, expected) in cases {
            let mut f = controller();
            f.on_state(&state);
            assert_eq!(f.step(), &expected);
        }
    }

    #[test]
    fn wait_password_does_not_clobber_mid_recovery() {
        let mut f = controller();
        f.on_state(&wait_password(""));
        assert_eq!(
            f.step(),
            &AuthStep::Password(PasswordStep {
                password_hint: "hint".into(),
                has_recovery_email_address: false,
                has_passport_data: false,
                recovery_email_address_pattern: String::new()
            })
        );
        // Enter recovery: request_recovery stays on Password until TDLib confirms.
        let cmds = f.request_recovery();
        assert!(matches!(f.step(), AuthStep::Password(_)));
        // A server WaitPassword with a pattern arrives before the ok; the step stays
        // Password (not yet confirmed) but the pattern is preserved for the ok handler.
        f.on_state(&wait_password("a***@e.com"));
        assert!(matches!(f.step(), AuthStep::Password(_)));
        // The correlated ok moves us to the recovery-code step with the stored pattern.
        f.on_reply(&ok_reply(&extra_of(&cmds)));
        assert_eq!(
            f.step(),
            &AuthStep::RecoveryCode {
                email_pattern: "a***@e.com".into()
            }
        );
        // A later WaitPassword while mid-recovery must not clobber the already-known
        // pattern (it is only back-filled when empty).
        f.on_state(&wait_password("b***@e.com"));
        assert_eq!(
            f.step(),
            &AuthStep::RecoveryCode {
                email_pattern: "a***@e.com".into()
            }
        );
    }

    // ------------------------------------------------------------- exact JSON

    #[test]
    fn submit_phone_json() {
        let mut f = controller();
        let v = as_value(&f.submit_phone("+1 555 000 1234"));
        assert_eq!(v["@type"], "setAuthenticationPhoneNumber");
        assert_eq!(v["phone_number"], "+1 555 000 1234");
        assert_eq!(v["settings"]["@type"], "phoneNumberAuthenticationSettings");
        assert!(is_auth_flow_extra(v["@extra"].as_str().unwrap()));
    }

    #[test]
    fn submit_invalid_phone_is_a_noop() {
        let mut f = controller();
        assert!(f.submit_phone("").is_empty());
        assert!(f.submit_phone("abc").is_empty());
        assert!(f.submit_phone("+1 (555) 000-1234").len() == 1);
    }

    #[test]
    fn request_qr_json_has_int53_ids_array() {
        let mut f = controller();
        let cmds = f.request_qr(&[1, 4223372036854775807]);
        let v = as_value(&cmds);
        assert_eq!(v["@type"], "requestQrCodeAuthentication");
        let ids = v["other_user_ids"].as_array().unwrap();
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0], json!(1));
        assert_eq!(ids[1], json!(4223372036854775807_i64));
    }

    #[test]
    fn submit_code_json() {
        let mut f = controller();
        let v = as_value(&f.submit_code("12345"));
        assert_eq!(v["@type"], "checkAuthenticationCode");
        assert_eq!(v["code"], "12345");
    }

    #[test]
    fn resend_code_uses_user_request_reason() {
        let mut f = controller();
        f.on_state(&state_wait_code());
        let now = Instant::now();
        f.start_code_countdown(now);
        // Still counting down -> no-op.
        assert!(f.resend_code(now).is_empty());
        // After the timeout it sends.
        let later = now + Duration::from_secs(61);
        let cmds = f.resend_code(later);
        let v = as_value(&cmds);
        assert_eq!(v["@type"], "resendAuthenticationCode");
        assert_eq!(v["reason"]["@type"], "resendCodeReasonUserRequest");
        assert!(is_auth_flow_extra(v["@extra"].as_str().unwrap()));
    }

    #[test]
    fn submit_email_and_email_code_json() {
        let mut f = controller();
        let v = as_value(&f.submit_email("a@b.com"));
        assert_eq!(v["@type"], "setAuthenticationEmailAddress");
        assert_eq!(v["email_address"], "a@b.com");

        let mut f = controller();
        let v = as_value(&f.submit_email_code("654321"));
        assert_eq!(v["@type"], "checkAuthenticationEmailCode");
        assert_eq!(v["code"]["@type"], "emailAddressAuthenticationCode");
        assert_eq!(v["code"]["code"], "654321");
    }

    #[test]
    fn submit_password_json() {
        let mut f = controller();
        let v = as_value(&f.submit_password("s3cret"));
        assert_eq!(v["@type"], "checkAuthenticationPassword");
        assert_eq!(v["password"], "s3cret");
    }

    #[test]
    fn recovery_requests_json() {
        let mut f = controller();
        f.on_state(&wait_password("a***@e.com"));
        let v = as_value(&f.request_recovery());
        assert_eq!(v["@type"], "requestAuthenticationPasswordRecovery");
        // The step stays on Password until the correlated ok confirms the request.
        assert_eq!(
            f.step(),
            &AuthStep::Password(PasswordStep {
                password_hint: "hint".into(),
                has_recovery_email_address: true,
                has_passport_data: false,
                recovery_email_address_pattern: "a***@e.com".into()
            })
        );
        // A fresh controller: request, then confirm with ok.
        let mut f = controller();
        f.on_state(&wait_password("a***@e.com"));
        let cmds = f.request_recovery();
        let extra = extra_of(&cmds);
        assert_eq!(
            f.step().clone(),
            AuthStep::Password(PasswordStep {
                password_hint: "hint".into(),
                has_recovery_email_address: true,
                has_passport_data: false,
                recovery_email_address_pattern: "a***@e.com".into()
            })
        );
        f.on_reply(&ok_reply(&extra));
        assert!(matches!(f.step(), AuthStep::RecoveryCode { .. }));

        let mut f = controller();
        let v = as_value(&f.submit_recovery_code("7777"));
        assert_eq!(v["@type"], "checkAuthenticationPasswordRecoveryCode");
        assert_eq!(v["recovery_code"], "7777");

        let mut f = controller();
        let v = as_value(&f.recover_password("7777", "newpass", "a hint"));
        assert_eq!(v["@type"], "recoverAuthenticationPassword");
        assert_eq!(v["recovery_code"], "7777");
        assert_eq!(v["new_password"], "newpass");
        assert_eq!(v["new_hint"], "a hint");
    }

    #[test]
    fn recovery_request_error_stays_on_password_with_retry() {
        let mut f = controller();
        f.on_state(&wait_password("a***@e.com"));
        let cmds = f.request_recovery();
        let extra = extra_of(&cmds);
        // Error: the user stays on Password, the safe message is shown, and the pending
        // request is cleared so a retry is possible.
        f.on_reply(&error_reply(&extra, 500, "Internally something went wrong"));
        assert!(matches!(f.step(), AuthStep::Password(_)));
        assert!(f.message().is_some());
        assert!(
            !f.busy(),
            "pending must be cleared so the recovery can be retried"
        );
        // A retry issues a fresh recovery request.
        let cmds2 = f.request_recovery();
        assert_eq!(
            as_value(&cmds2)["@type"],
            "requestAuthenticationPasswordRecovery"
        );
    }

    #[test]
    fn back_to_password_returns_to_password_step() {
        let mut f = controller();
        f.on_state(&wait_password("a***@e.com"));
        let cmds = f.request_recovery();
        let extra = extra_of(&cmds);
        f.on_reply(&ok_reply(&extra));
        assert!(matches!(f.step(), AuthStep::RecoveryCode { .. }));
        f.back_to_password();
        assert_eq!(
            f.step(),
            &AuthStep::Password(PasswordStep {
                password_hint: "hint".into(),
                has_recovery_email_address: true,
                has_passport_data: false,
                recovery_email_address_pattern: "a***@e.com".into()
            })
        );
    }

    #[test]
    fn auth_step_debug_redacts_qr_link() {
        let step = AuthStep::Qr {
            link: "tg://login?token=supersecret".into(),
        };
        let dbg = format!("{step:?}");
        assert!(
            !dbg.contains("supersecret"),
            "QR link must be redacted: {dbg}"
        );
        assert!(dbg.contains("Qr"));
        // Other steps still show useful, non-secret content.
        let pw = AuthStep::Password(PasswordStep {
            password_hint: "pet".into(),
            has_recovery_email_address: false,
            has_passport_data: false,
            recovery_email_address_pattern: String::new(),
        });
        let dbg = format!("{pw:?}");
        assert!(dbg.contains("pet"));
    }

    #[test]
    fn register_requires_tos_accept() {
        let mut f = controller();
        assert!(
            f.register("Ada", "Lovelace", false, false).is_empty(),
            "no ToS accept -> no request"
        );
        let v = as_value(&f.register("Ada", "Lovelace", false, true));
        assert_eq!(v["@type"], "registerUser");
        assert_eq!(v["first_name"], "Ada");
        assert_eq!(v["last_name"], "Lovelace");
        assert_eq!(v["disable_notification"], false);
    }

    #[test]
    fn log_out_is_armed_then_confirmed() {
        let mut f = controller();
        assert!(f.request_log_out().is_empty());
        assert!(f.logout_armed());
        let v = as_value(&f.confirm_log_out());
        assert_eq!(v["@type"], "logOut");
        assert!(!f.logout_armed());
    }

    #[test]
    fn log_out_cancel_and_unarmed_confirm_are_noops() {
        let mut f = controller();
        assert!(f.confirm_log_out().is_empty(), "unarmed confirm is a no-op");
        f.request_log_out();
        assert!(f.cancel_log_out().is_empty());
        assert!(!f.logout_armed());
        assert!(f.confirm_log_out().is_empty());
    }

    // ------------------------------------------------- correlation / epoch

    #[test]
    fn correlated_ok_clears_pending_and_message() {
        let mut f = controller();
        let cmds = f.submit_code("12345");
        let extra = extra_of(&cmds);
        assert!(f.busy());
        // A foreign tag is ignored.
        assert!(
            f.on_reply(&json!({"@type": "ok", "@extra": "fzdt0"}))
                .is_empty()
        );
        assert!(f.busy());
        f.on_reply(&ok_reply(&extra));
        assert!(!f.busy());
        assert_eq!(f.message(), None);
    }

    #[test]
    fn stale_token_and_foreign_reply_are_dropped() {
        let mut f = controller();
        let cmds = f.submit_code("a");
        let extra = extra_of(&cmds);
        // A reply for a token that was superseded is dropped.
        let cmds2 = f.submit_code("b"); // pending exists -> no-op, same token.
        assert_eq!(cmds2.len(), 0);
        // Wrong token.
        f.on_reply(&json!({"@type": "ok", "@extra": "fzauffff"}));
        assert!(f.busy(), "non-matching token must not clear pending");
        // Garbage / non-extra.
        f.on_reply(&json!({"@type": "ok"}));
        assert!(f.busy());
        // The genuine token clears.
        f.on_reply(&ok_reply(&extra));
        assert!(!f.busy());
    }

    #[test]
    fn stale_epoch_reply_is_dropped() {
        let mut f = controller();
        let cmds = f.submit_phone("+15551234567");
        let extra = extra_of(&cmds);
        // Advance the epoch without clearing pending (simulates an auth reset that
        // also cleared pending, but the epoch guard must still drop a kept reply).
        f.epoch = f.epoch.next();
        f.on_reply(&ok_reply(&extra));
        assert!(f.busy(), "old-epoch reply must not clear the pending slot");
    }

    #[test]
    fn reset_clears_state_and_drops_old_replies() {
        let mut f = controller();
        let cmds = f.submit_phone("+15551234567");
        let extra = extra_of(&cmds);
        let e0 = f.epoch();
        f.reset();
        assert_ne!(f.epoch(), e0);
        assert!(!f.busy());
        assert_eq!(f.step(), &AuthStep::Waiting);
        // A reply for the old epoch/token is dropped (no pending -> no effect).
        assert!(f.on_reply(&ok_reply(&extra)).is_empty());
        assert!(!f.busy());
    }

    #[test]
    fn only_one_request_in_flight() {
        let mut f = controller();
        let c1 = f.submit_phone("+15551234567");
        assert_eq!(c1.len(), 1);
        // Every other action is a no-op while a request is pending.
        assert!(f.submit_code("x").is_empty());
        assert!(f.submit_email("a@b.c").is_empty());
        assert!(f.submit_password("p").is_empty());
        assert!(f.request_qr(&[]).is_empty());
        assert!(f.resend_code(Instant::now()).is_empty());
        assert!(f.request_recovery().is_empty());
        assert!(f.register("A", "B", false, true).is_empty());
        assert!(f.confirm_log_out().is_empty());
        let extra = extra_of(&c1);
        f.on_reply(&ok_reply(&extra));
        assert!(!f.busy());
        // Now a fresh request is allowed.
        assert_eq!(f.submit_code("12345").len(), 1);
    }

    // ------------------------------------------------------- resend countdown

    #[test]
    fn countdown_blocks_resend_until_timeout() {
        let mut f = controller();
        f.on_state(&state_wait_code());
        let now = Instant::now();
        assert_eq!(
            f.code_resend_remaining(now),
            None,
            "no anchor yet -> no countdown"
        );
        f.start_code_countdown(now);
        let remaining = f.code_resend_remaining(now).expect("countdown armed");
        assert!(remaining <= Duration::from_secs(60));
        assert!(!f.can_resend(now));
        assert!(
            f.resend_code(now).is_empty(),
            "resend blocked during countdown"
        );
        // Just before the deadline still blocked.
        let almost = now + Duration::from_secs(59);
        assert!(f.resend_code(almost).is_empty());
        // At/after the deadline allowed.
        let later = now + Duration::from_secs(61);
        assert!(f.can_resend(later));
        assert_eq!(f.resend_code(later).len(), 1);
    }

    #[test]
    fn new_code_restarts_countdown() {
        let mut f = controller();
        f.on_state(&state_wait_code());
        let now = Instant::now();
        f.start_code_countdown(now);
        assert!(!f.can_resend(now));
        // A brand-new code_info resets the anchor.
        f.on_state(&state_wait_code());
        assert_eq!(f.code_resend_remaining(now), None, "new code must re-arm");
        f.start_code_countdown(now);
        assert!(f.code_resend_remaining(now).is_some());
    }

    #[test]
    fn resend_code_disallowed_while_pending() {
        let mut f = controller();
        f.on_state(&state_wait_code());
        let now = Instant::now();
        f.start_code_countdown(now);
        // Force pending by issuing another request after the countdown elapsed.
        let later = now + Duration::from_secs(61);
        assert_eq!(f.resend_code(later).len(), 1);
        // Now a request is in flight; a second resend is a no-op.
        assert!(f.resend_code(later).is_empty());
    }

    // ---------------------------------------------------------------- secrets

    #[test]
    fn secret_debug_never_prints_value() {
        let secret = Secret::from("12345");
        let out = format!("{secret:?}");
        assert!(!out.contains("12345"));
        assert!(out.contains("Secret"));
    }

    #[test]
    fn auth_ui_state_debug_masks_secrets() {
        let mut state = AuthUiState::new();
        state.code = Secret::from("12345");
        state.password = Secret::from("s3cret");
        state.email_code = Secret::from("000111");
        state.recovery_code = Secret::from("7777");
        state.new_password = Secret::from("n3w");
        state.phone = "+1 555".to_string();
        let out = format!("{state:?}");
        assert!(!out.contains("12345"));
        assert!(!out.contains("s3cret"));
        assert!(!out.contains("000111"));
        assert!(!out.contains("7777"));
        assert!(!out.contains("n3w"));
        assert!(out.contains("+1 555"), "non-secrets stay visible");
    }

    #[test]
    fn command_debug_redacts_secret_fields() {
        let mut f = controller();
        let cmds = f.submit_password("s3cret");
        let out = format!("{cmds:?}");
        assert!(
            !out.contains("s3cret"),
            "password must be redacted in Debug: {out}"
        );
        let cmds = f.recover_password("7777", "newpw", "hint");
        let out = format!("{cmds:?}");
        assert!(!out.contains("7777"));
        assert!(!out.contains("newpw"));
    }

    #[test]
    fn error_message_never_echoes_typed_secret() {
        let mut f = controller();
        let cmds = f.submit_code("12345");
        let extra = extra_of(&cmds);
        f.on_reply(&error_reply(&extra, 400, "PHONE_CODE_INVALID"));
        let message = f.message().expect("error must be visible");
        // The raw server string is mapped to friendly wording; the code is kept.
        assert!(!message.contains("PHONE_CODE_INVALID"));
        assert!(message.contains("400"));
        assert!(message.contains("invalid"));
        // The typed secret never appears in the message.
        assert!(!message.contains("12345"));
    }

    #[test]
    fn unknown_error_message_is_mapped_and_never_echoed() {
        let mut f = controller();
        let cmds = f.submit_code("12345");
        let extra = extra_of(&cmds);
        // An unrecognized (possibly secret-bearing) raw message collapses to a generic
        // phrase rather than being echoed verbatim.
        f.on_reply(&error_reply(
            &extra,
            429,
            "WEB: 0x7f9a ... some raw garbage",
        ));
        let message = f.message().expect("error must be visible");
        assert!(!message.contains("0x7f9a"));
        assert!(message.contains("429"));
        assert!(message.contains("server rejected"));
    }

    #[test]
    fn flood_wait_error_is_mapped_to_friendly_text() {
        let mut f = controller();
        let cmds = f.submit_code("12345");
        let extra = extra_of(&cmds);
        f.on_reply(&error_reply(&extra, 429, "FLOOD_WAIT_32"));
        let message = f.message().expect("error must be visible");
        assert!(!message.contains("FLOOD_WAIT"));
        assert!(message.contains("429"));
        assert!(message.contains("too many requests"));
    }

    #[test]
    fn secret_take_clears_for_zeroization() {
        let mut s = Secret::from("p@ss");
        assert_eq!(s.take().as_deref(), Some("p@ss"));
        assert!(s.is_empty());
    }

    // --------------------------------------------------------------- helpers

    #[test]
    fn phone_validation_rules() {
        assert!(is_valid_phone_number("+1 555 000 1234"));
        assert!(is_valid_phone_number("+1 (555) 000-1234"));
        assert!(is_valid_phone_number("5550001234"));
        assert!(!is_valid_phone_number(""));
        assert!(!is_valid_phone_number("abc"));
        assert!(!is_valid_phone_number("+1 555")); // 4 digits
        let mut long = String::new();
        for _ in 0..21 {
            long.push('5');
        }
        assert!(!is_valid_phone_number(&long));
    }

    #[test]
    fn extra_prefix_matches_only_fzau_hex_tokens() {
        assert!(is_auth_flow_extra("fzau0"));
        assert!(is_auth_flow_extra("fzauf"));
        assert!(!is_auth_flow_extra("fzau"));
        assert!(!is_auth_flow_extra("fzdt0")); // download lane
        assert!(!is_auth_flow_extra("fzaug")); // non-hex tail
    }

    #[test]
    fn qr_grid_is_square_with_quiet_zone() {
        let grid = build_qr("tg://login?token=abc", 4).expect("must encode");
        assert!(grid.width > 0);
        assert_eq!(grid.quiet, 4);
        assert_eq!(grid.side(), grid.width + 8);
        // Every row/col coordinate is addressable without panicking.
        for row in 0..grid.width {
            for col in 0..grid.width {
                let _ = grid.is_dark(row, col);
            }
        }
    }

    // -------------------------------------------------------------- egui render

    const SCREEN: egui::Vec2 = egui::vec2(460.0, 520.0);

    fn run(ctx: &egui::Context, events: Vec<egui::Event>, f: impl FnOnce(&mut egui::Ui)) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN)),
            events,
            ..Default::default()
        };
        let mut f = Some(f);
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                if let Some(f) = f.take() {
                    f(ui);
                }
            });
        });
    }

    fn capture(
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        flow: &mut AuthFlow,
        state: &mut AuthUiState,
    ) -> (Vec<Command>, Vec<egui::Rect>) {
        let mut out = Vec::new();
        let mut rects = Vec::new();
        let f = |ui: &mut egui::Ui| {
            out = show_inner(ui, flow, state, &mut rects, false);
        };
        run(ctx, events, f);
        (out, rects)
    }

    fn click(pos: egui::Pos2) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    fn click_nth(rects: &[egui::Rect], n: usize) -> Vec<egui::Event> {
        click(rects[n].center())
    }

    #[test]
    fn render_phone_idle_emits_nothing() {
        let ctx = egui::Context::default();
        let mut flow = controller();
        flow.on_state(&json!({"@type": "authorizationStateWaitPhoneNumber"}));
        let mut state = AuthUiState::new();
        let (cmds, _) = capture(&ctx, vec![], &mut flow, &mut state);
        assert!(cmds.is_empty(), "empty phone must not submit");
    }

    #[test]
    fn render_phone_next_submits_the_phone() {
        let ctx = egui::Context::default();
        let mut flow = controller();
        flow.on_state(&json!({"@type": "authorizationStateWaitPhoneNumber"}));
        let mut state = AuthUiState::new();
        state.phone = "+1 555 000 1234".to_string();
        let (_, rects) = capture(&ctx, vec![], &mut flow, &mut state);
        // [0]=Next, [1]=Log in by QR code.
        let events = click_nth(&rects, 0);
        let (cmds, _) = capture(&ctx, events, &mut flow, &mut state);
        let v = as_value(&cmds);
        assert_eq!(v["@type"], "setAuthenticationPhoneNumber");
        assert_eq!(v["phone_number"], "+1 555 000 1234");
    }

    #[test]
    fn render_password_clears_secret_after_submit() {
        let ctx = egui::Context::default();
        let mut flow = controller();
        flow.on_state(&json!({
            "@type": "authorizationStateWaitPassword",
            "password_hint": "hint",
            "has_recovery_email_address": false,
            "has_passport_data": false,
            "recovery_email_address_pattern": "",
        }));
        let mut state = AuthUiState::new();
        state.password = Secret::from("s3cret");
        let (_, rects) = capture(&ctx, vec![], &mut flow, &mut state);
        // [0]=Sign in (the only recorded button when no recovery email).
        let events = click_nth(&rects, 0);
        let (cmds, _) = capture(&ctx, events, &mut flow, &mut state);
        let v = as_value(&cmds);
        assert_eq!(v["@type"], "checkAuthenticationPassword");
        assert_eq!(v["password"], "s3cret");
        // After the send the secret is cleared (best-effort zeroization).
        assert!(state.password.is_empty());
    }

    #[test]
    fn render_qr_shows_no_link_text() {
        let ctx = egui::Context::default();
        let mut flow = controller();
        flow.on_state(&json!({"@type": "authorizationStateWaitOtherDeviceConfirmation", "link": "tg://login?token=abc"}));
        let mut state = AuthUiState::new();
        let (cmds, _) = capture(&ctx, vec![], &mut flow, &mut state);
        assert!(cmds.is_empty());
        // A QR grid is built (the raw link is not rendered as a label).
        assert!(flow.qr_grid("tg://login?token=abc").is_some());
    }

    #[test]
    fn auth_ui_state_reset_restores_defaults() {
        let mut state = AuthUiState::new();
        state.phone = "+1 555".to_string();
        state.code = Secret::from("12345");
        state.email_address = "a@b.c".to_string();
        state.password = Secret::from("s3cret");
        state.first_name = "Ada".to_string();
        state.accept_tos = true;
        state.reset();
        assert_eq!(state, AuthUiState::new());
        assert!(!state.accept_tos);
        assert!(state.code.is_empty());
    }

    #[test]
    fn render_every_step_smoke() {
        let ctx = egui::Context::default();
        let code_step = CodeStep {
            phone_number: "+15551234567".into(),
            delivery: CodeDelivery::Sms { length: 5 },
            next_type: Some(CodeDelivery::Call { length: 6 }),
            timeout_seconds: 60,
        };
        let steps = vec![
            AuthStep::Waiting,
            AuthStep::Phone,
            AuthStep::Code(code_step),
            AuthStep::Email(EmailStep {
                allow_apple_id: true,
                allow_google_id: false,
            }),
            AuthStep::EmailCode(EmailCodeStep {
                allow_apple_id: false,
                allow_google_id: true,
                email_pattern: "a***@e.com".into(),
                length: 6,
            }),
            AuthStep::Password(PasswordStep {
                password_hint: "hint".into(),
                has_recovery_email_address: false,
                has_passport_data: false,
                recovery_email_address_pattern: String::new(),
            }),
            AuthStep::Qr {
                link: "tg://login?token=abc".into(),
            },
            AuthStep::Registration(RegistrationStep {
                terms_text: "Please agree".into(),
                min_user_age: 16,
            }),
            AuthStep::RecoveryCode {
                email_pattern: "a***@e.com".into(),
            },
            AuthStep::RecoverPassword,
            AuthStep::LoggingOut,
            AuthStep::Closing,
            AuthStep::Closed,
            AuthStep::Ready,
        ];
        for step in steps {
            let mut flow = controller();
            flow.step = step;
            let mut state = AuthUiState::new();
            let (cmds, _) = capture(&ctx, vec![], &mut flow, &mut state);
            assert!(
                cmds.is_empty(),
                "no user input must never emit a command, got {cmds:?}"
            );
        }
    }

    #[test]
    fn show_wrapper_renders_without_panicking() {
        let ctx = egui::Context::default();
        let mut flow = controller();
        flow.step = AuthStep::Phone;
        let mut state = AuthUiState::new();
        let mut cmds = Vec::new();
        let f = |ui: &mut egui::Ui| {
            cmds = show(ui, &mut flow, &mut state, false);
        };
        run(&ctx, vec![], f);
        assert!(cmds.is_empty());
    }
}
