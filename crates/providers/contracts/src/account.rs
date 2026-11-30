//! The account lifecycle of one service.
//!
//! [`Account`] owns the connection state, runs the provider's sign-in, saves and removes the
//! credential in the [`CredentialStore`] and ends the session's requests on sign-out or
//! reconnect. A [`SessionKind::Credential`] account signs in with an [`AuthFlow`] and keeps its
//! token in the store. A [`SessionKind::BrowserProfile`] account signs in with a
//! [`ProfileSession`]: the browser profile keeps the session, the store keeps only the account
//! reference, restoring inspects the live session and signing out clears the profile.
//!
//! Every change publishes a new [`Versioned`] [`AccountStatus`]; the UI awaits
//! [`Account::changed`] and applies [`Account::status`] through a `SnapshotGate`. Lifecycle
//! changes also go to [`AccountEvent`] subscribers such as playback and scrobbling controllers.
//!
//! Methods that touch the store, the browser profile or the network block; call them off the UI
//! thread.

use std::future::Future;
use std::pin::Pin;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use parabolica_domain::control::{
    CancelToken, GenerationCounter, SnapshotSequencer, SnapshotVersion, Versioned,
};

use crate::auth::profile::{ProfileSession, ProfileState};
use crate::auth::{AuthAttempt, AuthFlow, AuthorizationError, Browser, SignedIn};
use crate::capabilities::Reachability;
use crate::credentials::{CredentialStore, StoredCredential};
use crate::error::{ProviderError, ProviderErrorKind};
use crate::requests::{Request, RequestScope, SessionGate};
use crate::service::{AccountIdentity, ServiceId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Connection {
    SignedOut,
    Connected(AccountIdentity),
    /// The service rejected the saved sign-in. The credential stays saved until the user
    /// reconnects the same account or disconnects.
    Expired(AccountIdentity),
}

impl Connection {
    pub fn account(&self) -> Option<&AccountIdentity> {
        match self {
            Self::SignedOut => None,
            Self::Connected(account) | Self::Expired(account) => Some(account),
        }
    }
}

/// Where a signed-in session is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionKind {
    /// A token or key saved in the credential store.
    Credential,
    /// Cookies in an app-owned browser profile. The credential store keeps only the account
    /// reference, with no secret.
    BrowserProfile,
}

/// The last failure, kept until the next account action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountProblem {
    /// The saved sign-in could not be read at startup, or a browser-profile session could not be
    /// checked.
    Restore(ProviderError),
    /// A browser-profile session is connected, but its account reference could not be saved, so a
    /// later reconnect cannot check that it is the same account.
    Remember(ProviderError),
    SignIn(ProviderError),
    /// The saved sign-in could not be removed; the account is still connected.
    Remove(ProviderError),
    /// The local sign-in was removed, but the service did not confirm revoking it.
    Revoke(ProviderError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountStatus {
    pub service: ServiceId,
    pub connection: Connection,
    pub signing_in: bool,
    /// A browser-profile session is being inspected.
    pub checking: bool,
    /// Whether the service answered the last check or request.
    pub reachability: Reachability,
    pub problem: Option<AccountProblem>,
}

/// Lifecycle changes for controllers that hold provider sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountEvent {
    /// A saved sign-in was restored or a new one accepted.
    Connected(AccountIdentity),
    Expired(AccountIdentity),
    /// Stop provider playback and pending work for this service.
    SignedOut,
}

#[derive(Debug)]
enum SignInMethod {
    /// The provider has no sign-in yet; a saved credential can still be restored and removed.
    None,
    Credential(Arc<dyn AuthFlow>),
    Profile(Arc<dyn ProfileSession>),
}

#[derive(Debug)]
pub struct Account {
    service: ServiceId,
    store: Arc<dyn CredentialStore>,
    method: SignInMethod,
    session: Arc<SessionGate>,
    attempts: GenerationCounter,
    /// Held across credential store and profile calls, so sign-in, sign-out and expiry apply
    /// atomically.
    state: Mutex<State>,
    /// Held only briefly, so the UI can read the status while the store is busy.
    published: Mutex<Published>,
}

#[derive(Debug)]
struct State {
    status: AccountStatus,
    snapshots: SnapshotSequencer,
    attempt: Option<CancelToken>,
    subscribers: Vec<Sender<AccountEvent>>,
}

#[derive(Debug)]
struct Published {
    snapshot: Versioned<AccountStatus>,
    watchers: Vec<Waker>,
}

impl State {
    /// Publishes the current status as a new snapshot and wakes [`Changed`] futures.
    fn publish(&mut self, published: &Mutex<Published>) -> Versioned<AccountStatus> {
        let snapshot = self.snapshots.wrap(self.status.clone());
        let mut published = published.lock().unwrap();
        published.snapshot = snapshot.clone();
        for watcher in published.watchers.drain(..) {
            watcher.wake();
        }
        snapshot
    }

    fn emit(&mut self, event: AccountEvent) {
        self.subscribers
            .retain(|subscriber| subscriber.send(event.clone()).is_ok());
    }

    fn cancel_attempt(&mut self, attempts: &GenerationCounter) {
        if let Some(attempt) = self.attempt.take() {
            attempt.cancel();
        }
        attempts.advance();
        self.status.signing_in = false;
    }
}

impl Account {
    /// `flow` is `None` until the provider implements sign-in; the account can still restore and
    /// remove a saved credential.
    pub fn new(
        service: ServiceId,
        store: Arc<dyn CredentialStore>,
        flow: Option<Arc<dyn AuthFlow>>,
    ) -> Self {
        let method = match flow {
            Some(flow) => SignInMethod::Credential(flow),
            None => SignInMethod::None,
        };
        Self::with_method(service, store, method)
    }

    /// An account whose session lives in an app-owned browser profile.
    pub fn with_profile(
        service: ServiceId,
        store: Arc<dyn CredentialStore>,
        profile: Arc<dyn ProfileSession>,
    ) -> Self {
        Self::with_method(service, store, SignInMethod::Profile(profile))
    }

    fn with_method(
        service: ServiceId,
        store: Arc<dyn CredentialStore>,
        method: SignInMethod,
    ) -> Self {
        let status = AccountStatus {
            service,
            connection: Connection::SignedOut,
            signing_in: false,
            checking: false,
            reachability: Reachability::Online,
            problem: None,
        };
        let mut snapshots = SnapshotSequencer::default();
        Self {
            service,
            store,
            method,
            session: Arc::default(),
            attempts: GenerationCounter::default(),
            published: Mutex::new(Published {
                snapshot: snapshots.wrap(status.clone()),
                watchers: Vec::new(),
            }),
            state: Mutex::new(State {
                status,
                snapshots,
                attempt: None,
                subscribers: Vec::new(),
            }),
        }
    }

    pub fn service(&self) -> ServiceId {
        self.service
    }

    pub fn can_sign_in(&self) -> bool {
        !matches!(self.method, SignInMethod::None)
    }

    pub fn session_kind(&self) -> SessionKind {
        match self.method {
            SignInMethod::Profile(_) => SessionKind::BrowserProfile,
            SignInMethod::None | SignInMethod::Credential(_) => SessionKind::Credential,
        }
    }

    /// The latest published status.
    pub fn status(&self) -> Versioned<AccountStatus> {
        self.published.lock().unwrap().snapshot.clone()
    }

    /// Resolves once a status newer than `seen` has been published.
    pub fn changed(&self, seen: SnapshotVersion) -> Changed<'_> {
        Changed {
            account: self,
            seen,
        }
    }

    pub fn subscribe(&self) -> Receiver<AccountEvent> {
        let (sender, receiver) = mpsc::channel();
        self.state.lock().unwrap().subscribers.push(sender);
        receiver
    }

    /// A request stream bound to this account's session.
    pub fn requests(&self) -> RequestScope {
        RequestScope::new(self.service, self.session.clone())
    }

    /// Loads the saved sign-in. Blocks on the credential store.
    ///
    /// A browser-profile account inspects the live session instead of trusting the saved
    /// reference, and can be restored again at any time to re-check it: a signed-in profile is
    /// connected (and adopted if no reference was saved), a signed-out profile with a saved
    /// reference is expired, and an unreachable service keeps the saved reference with its
    /// reachability.
    pub fn restore(&self) -> Versioned<AccountStatus> {
        if let SignInMethod::Profile(profile) = &self.method {
            return self.restore_profile(profile.as_ref());
        }
        let mut state = self.state.lock().unwrap();
        if state.status.connection == Connection::SignedOut && !state.status.signing_in {
            match self.store.load(self.service) {
                Ok(Some(credential)) => {
                    self.session.end();
                    state.status.connection = Connection::Connected(credential.account.clone());
                    state.emit(AccountEvent::Connected(credential.account));
                }
                Ok(None) => {}
                Err(error) => {
                    state.status.problem = Some(AccountProblem::Restore(ProviderError::new(
                        self.service,
                        error,
                    )));
                }
            }
        }
        state.publish(&self.published)
    }

    fn restore_profile(&self, profile: &dyn ProfileSession) -> Versioned<AccountStatus> {
        let mut state = self.state.lock().unwrap();
        if state.status.signing_in {
            return state.publish(&self.published);
        }
        state.status.checking = true;
        state.status.problem = None;
        state.publish(&self.published);

        let saved = match self.store.load(self.service) {
            Ok(saved) => saved.map(|credential| credential.account),
            Err(error) => {
                state.status.problem = Some(AccountProblem::Restore(ProviderError::new(
                    self.service,
                    error,
                )));
                None
            }
        };
        let inspected = profile.inspect();
        state.status.checking = false;
        match inspected {
            Ok(ProfileState::SignedIn(account)) => {
                state.status.reachability = Reachability::Online;
                match saved {
                    Some(saved) if saved.id != account.id => {
                        state.status.problem = Some(AccountProblem::SignIn(ProviderError::new(
                            self.service,
                            AuthorizationError::WrongAccount,
                        )));
                        self.expire(&mut state, saved);
                    }
                    saved => {
                        if saved.as_ref() != Some(&account) {
                            self.remember(&mut state, &account);
                        }
                        self.connect(&mut state, account);
                    }
                }
            }
            Ok(ProfileState::SignedOut) => {
                state.status.reachability = Reachability::Online;
                match saved {
                    Some(saved) => self.expire(&mut state, saved),
                    None => self.disconnect(&mut state),
                }
            }
            Err(error) => {
                let reachability = match &error.kind {
                    ProviderErrorKind::Unavailable(reason) => Reachability::from_reason(reason),
                    _ => None,
                };
                match reachability {
                    Some(reachability) => state.status.reachability = reachability,
                    None => state.status.problem = Some(AccountProblem::Restore(error)),
                }
                match saved {
                    Some(saved) => {
                        if state.status.connection.account() != Some(&saved) {
                            self.connect(&mut state, saved);
                        }
                    }
                    None => self.disconnect(&mut state),
                }
            }
        }
        state.publish(&self.published)
    }

    /// Connects `account`, ending the previous session unless it is already this account's.
    fn connect(&self, state: &mut State, account: AccountIdentity) {
        if state.status.connection == Connection::Connected(account.clone()) {
            return;
        }
        self.session.end();
        state.status.connection = Connection::Connected(account.clone());
        state.emit(AccountEvent::Connected(account));
    }

    fn expire(&self, state: &mut State, account: AccountIdentity) {
        if state.status.connection == Connection::Expired(account.clone()) {
            return;
        }
        state.status.connection = Connection::Expired(account.clone());
        state.emit(AccountEvent::Expired(account));
    }

    fn disconnect(&self, state: &mut State) {
        if state.status.connection == Connection::SignedOut {
            return;
        }
        self.session.end();
        state.status.connection = Connection::SignedOut;
        state.emit(AccountEvent::SignedOut);
    }

    /// Saves a browser-profile account's reference. A failure leaves the account connected and
    /// says so.
    fn remember(&self, state: &mut State, account: &AccountIdentity) {
        let reference = StoredCredential::reference(account.clone());
        if let Err(error) = self.store.save(self.service, &reference) {
            state.status.problem = Some(AccountProblem::Remember(ProviderError::new(
                self.service,
                error,
            )));
        }
    }

    /// Starts a sign-in, cancelling any earlier attempt. Returns `None` when the provider has no
    /// sign-in flow. A connected or expired account can only be reconnected as itself.
    pub fn begin_sign_in(&self) -> Option<(AuthAttempt, Versioned<AccountStatus>)> {
        if !self.can_sign_in() {
            return None;
        }
        let mut state = self.state.lock().unwrap();
        state.cancel_attempt(&self.attempts);
        let cancel = CancelToken::new();
        let attempt = AuthAttempt::new(
            self.service,
            self.attempts.advance(),
            state.status.connection.account().cloned(),
            cancel.clone(),
        );
        state.attempt = Some(cancel);
        state.status.signing_in = true;
        state.status.problem = None;
        Some((attempt, state.publish(&self.published)))
    }

    /// Runs the provider's sign-in for `attempt` and applies the result. Blocks until the
    /// browser flow ends. Returns `None` when a newer attempt or a sign-out superseded it.
    ///
    /// A browser-profile account shows the provider's page in its own window and ignores
    /// `browser`.
    pub fn sign_in(
        &self,
        attempt: &AuthAttempt,
        browser: &dyn Browser,
    ) -> Option<Versioned<AccountStatus>> {
        match &self.method {
            SignInMethod::None => None,
            SignInMethod::Credential(flow) => {
                let result = flow.sign_in(attempt, browser);
                self.finish_sign_in(attempt, result)
            }
            SignInMethod::Profile(profile) => {
                let result = profile.sign_in(attempt);
                self.finish_profile_sign_in(profile.as_ref(), attempt, result)
            }
        }
    }

    /// Applies a sign-in result. A superseded attempt changes nothing and its secret is dropped.
    /// A reconnect that signed in to a different account is rejected and saves nothing.
    pub fn finish_sign_in(
        &self,
        attempt: &AuthAttempt,
        result: Result<SignedIn, ProviderError>,
    ) -> Option<Versioned<AccountStatus>> {
        let mut state = self.state.lock().unwrap();
        if !self.attempts.is_current(attempt.generation()) {
            return None;
        }
        state.attempt = None;
        state.status.signing_in = false;
        self.attempts.advance();

        match result {
            Err(error) if error.is_cancelled() => {}
            Err(error) => state.status.problem = Some(AccountProblem::SignIn(error)),
            Ok(signed_in) => {
                if attempt
                    .reconnecting()
                    .is_some_and(|expected| expected.id != signed_in.account.id)
                {
                    state.status.problem = Some(AccountProblem::SignIn(
                        attempt.fail(AuthorizationError::WrongAccount),
                    ));
                    return Some(state.publish(&self.published));
                }
                let credential = StoredCredential {
                    account: signed_in.account,
                    secret: signed_in.secret,
                };
                match self.store.save(self.service, &credential) {
                    Ok(()) => {
                        self.session.end();
                        state.status.connection = Connection::Connected(credential.account.clone());
                        state.emit(AccountEvent::Connected(credential.account));
                    }
                    Err(error) => {
                        state.status.problem = Some(AccountProblem::SignIn(ProviderError::new(
                            self.service,
                            error,
                        )));
                    }
                }
            }
        }
        Some(state.publish(&self.published))
    }

    /// Applies a browser-profile sign-in. The profile already holds the new session, so a
    /// reconnect that signed in to a different account clears the profile before it is rejected.
    fn finish_profile_sign_in(
        &self,
        profile: &dyn ProfileSession,
        attempt: &AuthAttempt,
        result: Result<AccountIdentity, ProviderError>,
    ) -> Option<Versioned<AccountStatus>> {
        let mut state = self.state.lock().unwrap();
        if !self.attempts.is_current(attempt.generation()) {
            return None;
        }
        state.attempt = None;
        state.status.signing_in = false;
        self.attempts.advance();

        match result {
            Err(error) if error.is_cancelled() => {}
            Err(error) => state.status.problem = Some(AccountProblem::SignIn(error)),
            Ok(account) => {
                if attempt
                    .reconnecting()
                    .is_some_and(|expected| expected.id != account.id)
                {
                    let problem = match profile.clear() {
                        Ok(()) => attempt.fail(AuthorizationError::WrongAccount),
                        Err(error) => error,
                    };
                    state.status.problem = Some(AccountProblem::SignIn(problem));
                    return Some(state.publish(&self.published));
                }
                state.status.reachability = Reachability::Online;
                self.remember(&mut state, &account);
                self.connect(&mut state, account);
            }
        }
        Some(state.publish(&self.published))
    }

    pub fn cancel_sign_in(&self) -> Versioned<AccountStatus> {
        let mut state = self.state.lock().unwrap();
        state.cancel_attempt(&self.attempts);
        state.publish(&self.published)
    }

    /// Removes the saved sign-in, ends the session and asks the service to revoke it. Blocks on
    /// the credential store and the network.
    ///
    /// If the credential cannot be removed, nothing else changes and the problem says so. A
    /// failed revocation does not restore the local sign-in.
    ///
    /// A browser-profile account clears the profile first: the provider stops playback, clears
    /// cookies and browsing data, waits for the browser to exit and checks that a fresh load is
    /// signed out. Only then is the reference removed and the account signed out. If clearing
    /// fails, the account stays connected with its reference saved, so a restart still offers
    /// Disconnect. If the reference cannot be removed after clearing, the account is expired:
    /// the session is gone, and Disconnect can be retried.
    pub fn sign_out(&self) -> Versioned<AccountStatus> {
        if let SignInMethod::Profile(profile) = &self.method {
            return self.sign_out_profile(profile.as_ref());
        }
        let (flow, saved, signed_out) = {
            let mut state = self.state.lock().unwrap();
            state.cancel_attempt(&self.attempts);
            let saved = self.store.load(self.service);
            if let Err(error) = self.store.delete(self.service) {
                state.status.problem = Some(AccountProblem::Remove(ProviderError::new(
                    self.service,
                    error,
                )));
                return state.publish(&self.published);
            }
            self.session.end();
            state.status.connection = Connection::SignedOut;
            state.status.problem = None;
            state.emit(AccountEvent::SignedOut);
            let signed_out = state.publish(&self.published);
            let SignInMethod::Credential(flow) = &self.method else {
                return signed_out;
            };
            (flow, saved, signed_out)
        };

        let revoked = match saved {
            Ok(Some(credential)) => flow.revoke(&credential),
            Ok(None) => Ok(()),
            // The secret was removed, but it could not be read to revoke it.
            Err(error) => Err(ProviderError::new(self.service, error)),
        };
        let Err(error) = revoked else {
            return signed_out;
        };
        let mut state = self.state.lock().unwrap();
        // A newer action owns the status now; its problem is not this revocation's.
        if self.status().version != signed_out.version {
            return self.status();
        }
        state.status.problem = Some(AccountProblem::Revoke(error));
        state.publish(&self.published)
    }

    fn sign_out_profile(&self, profile: &dyn ProfileSession) -> Versioned<AccountStatus> {
        let mut state = self.state.lock().unwrap();
        state.cancel_attempt(&self.attempts);
        if let Err(error) = profile.clear() {
            state.status.problem = Some(AccountProblem::Remove(error));
            return state.publish(&self.published);
        }
        if let Err(error) = self.store.delete(self.service) {
            state.status.problem = Some(AccountProblem::Remove(ProviderError::new(
                self.service,
                error,
            )));
            if let Some(account) = state.status.connection.account().cloned() {
                self.session.end();
                self.expire(&mut state, account);
            }
            return state.publish(&self.published);
        }
        state.status.problem = None;
        state.status.reachability = Reachability::Online;
        self.session.end();
        state.status.connection = Connection::SignedOut;
        state.emit(AccountEvent::SignedOut);
        state.publish(&self.published)
    }

    /// Marks the account expired when a request of the current session finds the sign-in
    /// rejected, and records an unreachable service. Errors from earlier sessions and other
    /// errors change nothing.
    pub fn report(
        &self,
        request: &Request,
        error: &ProviderError,
    ) -> Option<Versioned<AccountStatus>> {
        let reachability = match &error.kind {
            ProviderErrorKind::Unavailable(reason) => Reachability::from_reason(reason),
            _ => None,
        };
        if !error.ends_session() && reachability.is_none() {
            return None;
        }
        let mut state = self.state.lock().unwrap();
        if request.service() != self.service || !self.session.is_current(request.epoch()) {
            return None;
        }
        if let Some(reachability) = reachability {
            if state.status.reachability == reachability {
                return None;
            }
            state.status.reachability = reachability;
            return Some(state.publish(&self.published));
        }
        let Connection::Connected(account) = &state.status.connection else {
            return None;
        };
        let account = account.clone();
        state.status.connection = Connection::Expired(account.clone());
        state.emit(AccountEvent::Expired(account));
        Some(state.publish(&self.published))
    }
}

/// Future returned by [`Account::changed`].
#[derive(Debug)]
pub struct Changed<'a> {
    account: &'a Account,
    seen: SnapshotVersion,
}

impl Future for Changed<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut published = self.account.published.lock().unwrap();
        if published.snapshot.version > self.seen {
            return Poll::Ready(());
        }
        if !published
            .watchers
            .iter()
            .any(|watcher| watcher.will_wake(cx.waker()))
        {
            published.watchers.push(cx.waker().clone());
        }
        Poll::Pending
    }
}
