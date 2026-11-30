//! Browser-profile sessions: the profile holds the session, the store holds only the account
//! reference, restore inspects the live session and sign-out clears the profile.

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;

use parabolica_domain::provider::UnavailableReason;
use parabolica_provider_contracts::account::{
    Account, AccountEvent, AccountProblem, Connection, SessionKind,
};
use parabolica_provider_contracts::auth::profile::{ProfileSession, ProfileState};
use parabolica_provider_contracts::auth::{AuthAttempt, AuthorizationError, Browser, Url};
use parabolica_provider_contracts::capabilities::{Reachability, Restriction};
use parabolica_provider_contracts::credentials::{
    CredentialError, CredentialStore, MemoryCredentialStore, StoredCredential,
};
use parabolica_provider_contracts::error::{ProviderError, ProviderErrorKind};
use parabolica_provider_contracts::service::{AccountIdentity, ServiceId};

const SERVICE: ServiceId = ServiceId::YOUTUBE_MUSIC;

fn identity(id: &str) -> AccountIdentity {
    AccountIdentity {
        id: id.to_owned(),
        display_name: "Google account".to_owned(),
    }
}

fn unavailable(reason: UnavailableReason) -> ProviderError {
    ProviderError::unavailable(SERVICE, reason)
}

fn cancelled() -> ProviderError {
    ProviderError::new(SERVICE, ProviderErrorKind::Cancelled)
}

/// A fake browser profile: `signed_in` is the session the service would report.
#[derive(Debug, Default)]
struct FakeProfile {
    signed_in: Mutex<Option<AccountIdentity>>,
    inspect_failure: Mutex<Option<ProviderError>>,
    sign_in_results: Mutex<Vec<Result<AccountIdentity, ProviderError>>>,
    clear_failure: Mutex<Option<ProviderError>>,
    clears: Mutex<usize>,
}

impl FakeProfile {
    fn signed_in_as(id: &str) -> Self {
        let profile = Self::default();
        *profile.signed_in.lock().unwrap() = Some(identity(id));
        profile
    }

    fn then_sign_in(&self, result: Result<AccountIdentity, ProviderError>) {
        self.sign_in_results.lock().unwrap().insert(0, result);
    }

    fn session(&self) -> Option<AccountIdentity> {
        self.signed_in.lock().unwrap().clone()
    }

    fn clears(&self) -> usize {
        *self.clears.lock().unwrap()
    }
}

impl ProfileSession for FakeProfile {
    fn inspect(&self) -> Result<ProfileState, ProviderError> {
        if let Some(error) = self.inspect_failure.lock().unwrap().clone() {
            return Err(error);
        }
        Ok(match self.session() {
            Some(account) => ProfileState::SignedIn(account),
            None => ProfileState::SignedOut,
        })
    }

    fn sign_in(&self, attempt: &AuthAttempt) -> Result<AccountIdentity, ProviderError> {
        attempt.check()?;
        let result = self
            .sign_in_results
            .lock()
            .unwrap()
            .pop()
            .expect("no scripted sign-in");
        if let Ok(account) = &result {
            *self.signed_in.lock().unwrap() = Some(account.clone());
        }
        result
    }

    fn clear(&self) -> Result<(), ProviderError> {
        if let Some(error) = self.clear_failure.lock().unwrap().clone() {
            return Err(error);
        }
        *self.clears.lock().unwrap() += 1;
        *self.signed_in.lock().unwrap() = None;
        Ok(())
    }
}

#[derive(Debug)]
struct UnusedBrowser;

impl Browser for UnusedBrowser {
    fn open(&self, _: &Url) -> Result<(), AuthorizationError> {
        panic!("a browser-profile sign-in must not open the system browser");
    }
}

fn account(profile: &Arc<FakeProfile>) -> (Arc<MemoryCredentialStore>, Account) {
    let store = Arc::new(MemoryCredentialStore::new());
    let account = Account::with_profile(SERVICE, store.clone(), profile.clone());
    (store, account)
}

fn save_reference(store: &MemoryCredentialStore, id: &str) {
    store
        .save(SERVICE, &StoredCredential::reference(identity(id)))
        .unwrap();
}

fn sign_in(account: &Account) -> Option<Connection> {
    let (attempt, _) = account.begin_sign_in().unwrap();
    account
        .sign_in(&attempt, &UnusedBrowser)
        .map(|status| status.state.connection)
}

#[test]
fn a_profile_account_reports_its_session_kind_and_can_sign_in() {
    let profile = Arc::new(FakeProfile::default());
    let (_, account) = account(&profile);
    assert_eq!(account.session_kind(), SessionKind::BrowserProfile);
    assert!(account.can_sign_in());

    let store = Arc::new(MemoryCredentialStore::new());
    let credential = Account::new(SERVICE, store, None);
    assert_eq!(credential.session_kind(), SessionKind::Credential);
}

#[test]
fn restore_reports_the_live_session_not_the_saved_reference() {
    let profile = Arc::new(FakeProfile::default());
    let (store, account) = account(&profile);
    save_reference(&store, "a");
    let events = account.subscribe();

    let status = account.restore().state;
    assert_eq!(status.connection, Connection::Expired(identity("a")));
    assert!(!status.checking);
    assert_eq!(events.try_recv(), Ok(AccountEvent::Expired(identity("a"))));
    assert!(store.contains(SERVICE), "the reference stays for reconnect");
}

#[test]
fn restore_adopts_a_signed_in_profile_and_saves_only_its_reference() {
    let profile = Arc::new(FakeProfile::signed_in_as("a"));
    let (store, account) = account(&profile);
    let events = account.subscribe();

    let status = account.restore().state;
    assert_eq!(status.connection, Connection::Connected(identity("a")));
    assert_eq!(status.problem, None);
    assert_eq!(
        events.try_recv(),
        Ok(AccountEvent::Connected(identity("a")))
    );
    let saved = store.load(SERVICE).unwrap().unwrap();
    assert_eq!(saved.account, identity("a"));
    assert!(saved.secret.is_empty(), "no cookie or token is stored");
}

#[test]
fn restore_without_a_session_or_reference_stays_signed_out() {
    let profile = Arc::new(FakeProfile::default());
    let (store, account) = account(&profile);
    let events = account.subscribe();
    let status = account.restore().state;
    assert_eq!(status.connection, Connection::SignedOut);
    assert_eq!(status.reachability, Reachability::Online);
    assert!(events.try_recv().is_err());
    assert!(!store.contains(SERVICE));
}

#[test]
fn restore_rejects_a_profile_signed_in_to_another_account() {
    let profile = Arc::new(FakeProfile::signed_in_as("b"));
    let (store, account) = account(&profile);
    save_reference(&store, "a");

    let status = account.restore().state;
    assert_eq!(status.connection, Connection::Expired(identity("a")));
    assert_eq!(
        status.problem,
        Some(AccountProblem::SignIn(ProviderError::new(
            SERVICE,
            AuthorizationError::WrongAccount
        )))
    );
    assert_eq!(store.load(SERVICE).unwrap().unwrap().account, identity("a"));
}

#[test]
fn an_offline_check_keeps_the_saved_account_and_reports_offline() {
    let profile = Arc::new(FakeProfile::default());
    *profile.inspect_failure.lock().unwrap() = Some(unavailable(UnavailableReason::Offline));
    let (store, account) = account(&profile);
    save_reference(&store, "a");

    let status = account.restore().state;
    assert_eq!(status.connection, Connection::Connected(identity("a")));
    assert_eq!(status.reachability, Reachability::Offline);
    assert_eq!(status.problem, None);

    *profile.inspect_failure.lock().unwrap() = None;
    *profile.signed_in.lock().unwrap() = Some(identity("a"));
    let status = account.restore().state;
    assert_eq!(status.connection, Connection::Connected(identity("a")));
    assert_eq!(status.reachability, Reachability::Online);
}

#[test]
fn a_restricted_service_is_reported_as_restricted() {
    let profile = Arc::new(FakeProfile::default());
    *profile.inspect_failure.lock().unwrap() =
        Some(unavailable(UnavailableReason::RegionRestricted));
    let (_, account) = account(&profile);
    let status = account.restore().state;
    assert_eq!(status.connection, Connection::SignedOut);
    assert_eq!(
        status.reachability,
        Reachability::Restricted(Restriction::Region)
    );
}

#[test]
fn a_failed_check_is_a_restore_problem() {
    let profile = Arc::new(FakeProfile::default());
    let error = ProviderError::new(
        SERVICE,
        ProviderErrorKind::Protocol {
            detail: "the page did not report a session".to_owned(),
        },
    );
    *profile.inspect_failure.lock().unwrap() = Some(error.clone());
    let (_, account) = account(&profile);
    let status = account.restore().state;
    assert_eq!(status.connection, Connection::SignedOut);
    assert_eq!(status.problem, Some(AccountProblem::Restore(error)));
}

#[test]
fn sign_in_uses_the_profile_and_saves_only_the_reference() {
    let profile = Arc::new(FakeProfile::default());
    profile.then_sign_in(Ok(identity("a")));
    let (store, account) = account(&profile);
    let events = account.subscribe();

    assert_eq!(
        sign_in(&account),
        Some(Connection::Connected(identity("a")))
    );
    assert_eq!(
        events.try_recv(),
        Ok(AccountEvent::Connected(identity("a")))
    );
    let saved = store.load(SERVICE).unwrap().unwrap();
    assert!(saved.secret.is_empty());
}

#[test]
fn a_cancelled_sign_in_changes_nothing() {
    let profile = Arc::new(FakeProfile::default());
    profile.then_sign_in(Err(cancelled()));
    let (store, account) = account(&profile);
    let (attempt, status) = account.begin_sign_in().unwrap();
    assert!(status.state.signing_in);
    let status = account.sign_in(&attempt, &UnusedBrowser).unwrap().state;
    assert_eq!(status.connection, Connection::SignedOut);
    assert!(!status.signing_in);
    assert_eq!(status.problem, None);
    assert!(!store.contains(SERVICE));
}

#[test]
fn a_superseded_sign_in_is_dropped() {
    let profile = Arc::new(FakeProfile::default());
    profile.then_sign_in(Ok(identity("a")));
    let (store, account) = account(&profile);
    let (old, _) = account.begin_sign_in().unwrap();
    account.cancel_sign_in();
    assert!(old.is_cancelled());
    assert_eq!(account.sign_in(&old, &UnusedBrowser), None);
    assert_eq!(account.status().state.connection, Connection::SignedOut);
    assert!(!store.contains(SERVICE));
}

#[test]
fn reconnecting_as_another_account_clears_the_profile_and_is_rejected() {
    let profile = Arc::new(FakeProfile::default());
    let (store, account) = account(&profile);
    save_reference(&store, "a");
    account.restore();
    profile.then_sign_in(Ok(identity("b")));

    assert_eq!(sign_in(&account), Some(Connection::Expired(identity("a"))));
    let status = account.status().state;
    assert_eq!(
        status.problem,
        Some(AccountProblem::SignIn(ProviderError::new(
            SERVICE,
            AuthorizationError::WrongAccount
        )))
    );
    assert_eq!(
        profile.session(),
        None,
        "the other account's session is cleared"
    );
    assert_eq!(profile.clears(), 1);
    assert_eq!(store.load(SERVICE).unwrap().unwrap().account, identity("a"));
}

#[test]
fn reconnecting_the_same_account_restores_it() {
    let profile = Arc::new(FakeProfile::default());
    let (store, account) = account(&profile);
    save_reference(&store, "a");
    account.restore();
    profile.then_sign_in(Ok(identity("a")));
    assert_eq!(
        sign_in(&account),
        Some(Connection::Connected(identity("a")))
    );
    assert_eq!(profile.clears(), 0);
}

#[test]
fn a_reference_that_cannot_be_saved_leaves_the_account_connected_and_says_so() {
    let profile = Arc::new(FakeProfile::default());
    profile.then_sign_in(Ok(identity("a")));
    let (store, account) = account(&profile);
    let failure = CredentialError::Os {
        operation: "save",
        code: 5,
    };
    store.fail_with(Some(failure.clone()));
    assert_eq!(
        sign_in(&account),
        Some(Connection::Connected(identity("a")))
    );
    assert_eq!(
        account.status().state.problem,
        Some(AccountProblem::Remember(ProviderError::new(
            SERVICE, failure
        )))
    );
}

#[test]
fn sign_out_clears_the_profile_before_reporting_signed_out() {
    let profile = Arc::new(FakeProfile::signed_in_as("a"));
    let (store, account) = account(&profile);
    account.restore();
    let scope = account.requests();
    let request = scope.begin();
    let events = account.subscribe();

    let status = account.sign_out().state;
    assert_eq!(status.connection, Connection::SignedOut);
    assert_eq!(status.problem, None);
    assert_eq!(events.try_recv(), Ok(AccountEvent::SignedOut));
    assert_eq!(profile.clears(), 1);
    assert_eq!(profile.session(), None);
    assert!(!store.contains(SERVICE));
    assert!(request.is_cancelled(), "the session's requests end");
}

#[test]
fn a_profile_that_cannot_be_cleared_stays_connected_and_keeps_its_reference() {
    let profile = Arc::new(FakeProfile::signed_in_as("a"));
    let (store, account) = account(&profile);
    account.restore();
    let error = ProviderError::new(
        SERVICE,
        ProviderErrorKind::Protocol {
            detail: "the profile still reports a session".to_owned(),
        },
    );
    *profile.clear_failure.lock().unwrap() = Some(error.clone());
    let events = account.subscribe();

    let status = account.sign_out().state;
    assert_eq!(status.connection, Connection::Connected(identity("a")));
    assert_eq!(status.problem, Some(AccountProblem::Remove(error)));
    assert!(events.try_recv().is_err());
    assert_eq!(store.load(SERVICE).unwrap().unwrap().account, identity("a"));

    // An offline restart still knows the account, so Disconnect can be retried.
    *profile.inspect_failure.lock().unwrap() = Some(unavailable(UnavailableReason::Offline));
    let restarted = Account::with_profile(SERVICE, store.clone(), profile.clone());
    let status = restarted.restore().state;
    assert_eq!(status.connection, Connection::Connected(identity("a")));
    assert_eq!(status.reachability, Reachability::Offline);

    *profile.clear_failure.lock().unwrap() = None;
    let status = restarted.sign_out().state;
    assert_eq!(status.connection, Connection::SignedOut);
    assert_eq!(profile.session(), None);
    assert!(!store.contains(SERVICE));
}

#[test]
fn a_reference_that_cannot_be_removed_after_clearing_expires_the_account() {
    let profile = Arc::new(FakeProfile::signed_in_as("a"));
    let (store, account) = account(&profile);
    account.restore();
    let scope = account.requests();
    let request = scope.begin();
    store.fail_with(Some(CredentialError::Unavailable));
    let events = account.subscribe();

    let status = account.sign_out().state;
    assert_eq!(status.connection, Connection::Expired(identity("a")));
    assert_eq!(
        status.problem,
        Some(AccountProblem::Remove(ProviderError::new(
            SERVICE,
            CredentialError::Unavailable
        )))
    );
    assert_eq!(events.try_recv(), Ok(AccountEvent::Expired(identity("a"))));
    assert_eq!(profile.clears(), 1);
    assert_eq!(profile.session(), None);
    assert!(request.is_cancelled(), "the cleared session's requests end");

    store.fail_with(None);
    assert!(store.contains(SERVICE), "the reference is still saved");
    let status = account.sign_out().state;
    assert_eq!(status.connection, Connection::SignedOut);
    assert_eq!(status.problem, None);
    assert!(!store.contains(SERVICE));
}

#[test]
fn sign_out_cancels_a_sign_in_in_progress() {
    let profile = Arc::new(FakeProfile::default());
    let (_, account) = account(&profile);
    let account = Arc::new(account);
    let (attempt, _) = account.begin_sign_in().unwrap();
    account.sign_out();
    assert!(attempt.is_cancelled());
    assert!(!account.status().state.signing_in);
}

#[test]
fn an_offline_request_marks_the_service_offline_without_expiring_the_account() {
    let profile = Arc::new(FakeProfile::signed_in_as("a"));
    let (_, account) = account(&profile);
    account.restore();
    let scope = account.requests();
    let request = scope.begin();

    let status = account
        .report(&request, &unavailable(UnavailableReason::Offline))
        .unwrap()
        .state;
    assert_eq!(status.connection, Connection::Connected(identity("a")));
    assert_eq!(status.reachability, Reachability::Offline);
    assert_eq!(
        account.report(&request, &unavailable(UnavailableReason::Offline)),
        None,
        "an unchanged reachability publishes nothing"
    );

    let status = account
        .report(&request, &unavailable(UnavailableReason::SessionExpired))
        .unwrap()
        .state;
    assert_eq!(status.connection, Connection::Expired(identity("a")));
}

#[test]
fn checking_is_published_while_the_profile_is_inspected() {
    #[derive(Debug)]
    struct SlowProfile {
        started: Mutex<mpsc::Sender<()>>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl ProfileSession for SlowProfile {
        fn inspect(&self) -> Result<ProfileState, ProviderError> {
            self.started.lock().unwrap().send(()).unwrap();
            self.release.lock().unwrap().recv().unwrap();
            Ok(ProfileState::SignedOut)
        }

        fn sign_in(&self, _: &AuthAttempt) -> Result<AccountIdentity, ProviderError> {
            unreachable!()
        }

        fn clear(&self) -> Result<(), ProviderError> {
            unreachable!()
        }
    }

    let (started_tx, started) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let account = Arc::new(Account::with_profile(
        SERVICE,
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(SlowProfile {
            started: Mutex::new(started_tx),
            release: Mutex::new(release_rx),
        }),
    ));
    let restoring = {
        let account = account.clone();
        thread::spawn(move || account.restore())
    };
    started.recv().unwrap();
    assert!(account.status().state.checking);
    release.send(()).unwrap();
    assert!(!restoring.join().unwrap().state.checking);
}
