//! The machine-wide browser methods behind Settings › Browser. Site data is one set per machine,
//! shared by every Preview page, the agent's browser tools and a workflow's browser steps. Every
//! per-site act takes one origin and applies to its whole registrable domain, so a login cookie set
//! on the parent domain goes with it.

use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};
use url::Url;

use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::preview::page::PreviewPageId;
use crate::typescript::{Definition, TypeScriptModule};
use crate::web_address::web_address_fault;
use crate::wire::instant::WireInstant;
use crate::wire::integer::SafeInt;
use crate::wire::text::NonEmptyText;
use crate::wire::{Never, NullableSchema, True, literal, nullable};

/// A site's origin, `scheme://host` with a port only where it is not the scheme's own: an `http:`
/// or `https:` origin with no credentials, no path, no query and no fragment, exactly as the
/// WHATWG parser serializes it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct SiteOrigin(String);

impl SiteOrigin {
    /// `text` when it is a web origin written exactly as the parser serializes it, else `None`.
    pub fn new(text: String) -> Option<Self> {
        let address = Url::parse(&text).ok()?;
        let is_origin =
            web_address_fault(&address).is_none() && address.origin().ascii_serialization() == text;
        is_origin.then_some(Self(text))
    }

    /// The origin.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for SiteOrigin {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(String::deserialize(deserializer)?).ok_or_else(|| {
            D::Error::custom("origin must be an http(s) origin, scheme://host[:port]")
        })
    }
}

impl JsonSchema for SiteOrigin {
    fn schema_name() -> Cow<'static, str> {
        "SiteOrigin".into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "A site's origin: an http(s) origin, scheme://host[:port].",
            "type": "string",
            "format": "site-origin",
        })
    }
}

/// One site holding saved data. `hasCookies` is true while it holds at least one unexpired cookie,
/// and the row then reads `Saved cookies`; otherwise it holds other saved data and reads `Saved
/// site data`. Nothing here says whether the person is signed in, because a cookie does not prove
/// a login.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct BrowserSiteData {
    /// The site.
    pub origin: SiteOrigin,
    /// How much it saved, in bytes.
    pub size_bytes: SafeInt<0>,
    /// When it was last used.
    #[garde(dive)]
    pub last_used_at: WireInstant,
    /// Whether it holds an unexpired cookie.
    pub has_cookies: bool,
}

/// Every site with saved data, one per registrable domain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BrowserSiteDataListResponse {
    /// The sites.
    #[garde(dive)]
    pub sites: Vec<BrowserSiteData>,
}

/// Names one site: sign in to it, clear its cookies, or forget it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct BrowserSiteRequest {
    /// The site.
    pub origin: SiteOrigin,
}

/// The site opened in a page of its own that belongs to no session, over the machine's site data,
/// showing the address line and nothing else: in a window of the desktop's own where a desktop is
/// open, else on the headless host, where a device watches it through
/// `preview.screencast.subscribe` with no session. `preview.signInPage.close` closes it. What the
/// site saves there is kept for every browser.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct BrowserSiteSignInResponse {
    /// The sign-in page.
    pub page_id: PreviewPageId,
}

/// The site's cookies are gone across its registrable domain, and nothing else: its storage, cache
/// and service workers stay. It claims nothing about signing out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct BrowserCookieClearResponse {
    /// The site.
    pub origin: SiteOrigin,
    /// Always true.
    pub cleared: True,
}

/// Every kind of data the site saved is gone; a site holding nothing answers the same.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct BrowserSiteDataForgetResponse {
    /// The site.
    pub origin: SiteOrigin,
    /// Always true.
    pub forgotten: True,
}

/// Every site's saved data is gone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct BrowserSiteDataClearResponse {
    /// Always true.
    pub cleared: True,
}

/// An installed Chromium that runs pages: the desktop app's own, or an installed Chrome or Edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum BrowserInstalledChromiumSource {
    /// The desktop app's own.
    Desktop,
    /// An installed Chrome.
    Chrome,
    /// An installed Edge.
    Edge,
}

literal! {
    /// The Chromium the service fetched on first need, Chrome for Testing.
    pub enum BrowserFetchedChromiumSource = "chromeForTesting";
}

/// Why the daemon's headless Chromium cannot start on this machine, tagged on `reason`. Where a
/// command fixes it, `installStep` is that command, shown as text and never run, because it needs
/// an administrator. It is `browser.chromium.read`'s reading and the details of
/// `preview.browser.cannotStart`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "reason",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum BrowserChromiumCannotStart {
    /// The system lacks libraries the browser the service carries needs.
    MissingSystemLibraries {
        /// The command that installs them.
        install_step: NonEmptyText,
    },
    /// The system refuses the user namespace the browser's sandbox needs, as `AppArmor`'s
    /// restriction on unprivileged user namespaces does.
    SandboxRefused {
        /// The command that installs a profile allowing it for the fetched browser's path.
        install_step: NonEmptyText,
    },
    /// The service runs as root with the sandbox on, which Chromium refuses; no command fixes it.
    SandboxAsRoot {},
}

/// Declares one form of the Chromium reading: its source and when it was fetched, then the members
/// both forms share.
macro_rules! chromium_reading {
    ($(#[doc = $doc:literal])+ pub struct $name:ident { $($own:tt)* }) => {
        $(#[doc = $doc])+
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        #[schemars(inline)]
        #[garde(allow_unvalidated)]
        pub struct $name {
            $($own)*
            /// Its version.
            pub version: NonEmptyText,
            /// Why the headless Chromium cannot start here, or `null`.
            #[serde(deserialize_with = "nullable")]
            #[schemars(with = "NullableSchema<BrowserChromiumCannotStart>")]
            pub cannot_start: Option<BrowserChromiumCannotStart>,
            /// The version a fetch is fetching now, whoever started it, a sign-in included;
            /// absent when no fetch runs.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "NonEmptyText")]
            pub fetching_version: Option<NonEmptyText>,
        }
    };
}

chromium_reading! {
    /// The Chromium the service fetched, with when it was fetched.
    pub struct FetchedChromiumReading {
        /// The fetched Chromium.
        pub source: BrowserFetchedChromiumSource,
        /// When it was fetched.
        #[garde(dive)]
        pub fetched_at: WireInstant,
    }
}

chromium_reading! {
    /// An installed Chromium, never fetched.
    pub struct InstalledChromiumReading {
        /// Which one.
        pub source: BrowserInstalledChromiumSource,
        /// Always `null`: only a fetched Chromium has a fetch time.
        #[serde(deserialize_with = "nullable")]
        #[schemars(with = "NullableSchema<Never>")]
        pub fetched_at: Option<Never>,
    }
}

/// The Chromium in use, its version, when it was fetched, and the version a running fetch is
/// fetching; `fetchedAt` is set exactly when the source is the fetched one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
pub enum BrowserChromiumReadResponse {
    /// The fetched Chromium.
    Fetched(#[garde(dive)] FetchedChromiumReading),
    /// An installed Chromium.
    Installed(#[garde(dive)] InstalledChromiumReading),
}

/// The fetch started; its progress is a flow row. A fetch asked for during one joins it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct BrowserChromiumFetchResponse {
    /// Always true.
    pub started: True,
}

methods! {
    /// The `browser.*` methods the daemon answers.
    pub const BROWSER_METHOD_DESCRIPTORS = [
        /// Every site with saved data.
        BrowserSiteDataList = query "browser.siteData.list" {
            mutating: false,
            params: EmptyPayload,
            result: BrowserSiteDataListResponse,
            refusals: [],
        },
        /// Opens a site to sign in to it.
        BrowserSiteSignIn = mutation "browser.site.signIn" {
            mutating: true,
            params: BrowserSiteRequest,
            result: BrowserSiteSignInResponse,
            refusals: [PreviewBrowserCannotStart],
        },
        /// Clears a site's cookies.
        BrowserCookieClear = mutation "browser.cookie.clear" {
            mutating: true,
            params: BrowserSiteRequest,
            result: BrowserCookieClearResponse,
            refusals: [],
        },
        /// Forgets everything a site saved.
        BrowserSiteDataForget = mutation "browser.siteData.forget" {
            mutating: true,
            params: BrowserSiteRequest,
            result: BrowserSiteDataForgetResponse,
            refusals: [],
        },
        /// Clears every site's saved data.
        BrowserSiteDataClear = mutation "browser.siteData.clear" {
            mutating: true,
            params: EmptyPayload,
            result: BrowserSiteDataClearResponse,
            refusals: [],
        },
        /// The Chromium in use.
        BrowserChromiumRead = query "browser.chromium.read" {
            mutating: false,
            params: EmptyPayload,
            result: BrowserChromiumReadResponse,
            refusals: [],
        },
        /// Fetches Chrome for Testing.
        BrowserChromiumFetch = mutation "browser.chromium.fetch" {
            mutating: true,
            params: EmptyPayload,
            result: BrowserChromiumFetchResponse,
            refusals: [],
        },
    ];
}

/// The TypeScript module of the machine-wide browser methods.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "browser",
    doc: "The machine-wide browser methods behind Settings › Browser.",
    definitions: &[
        Definition::read::<SiteOrigin>(),
        Definition::read::<BrowserSiteData>(),
        Definition::read::<BrowserSiteDataListResponse>(),
        Definition::read::<BrowserSiteRequest>(),
        Definition::read::<BrowserSiteSignInResponse>(),
        Definition::read::<BrowserCookieClearResponse>(),
        Definition::read::<BrowserSiteDataForgetResponse>(),
        Definition::read::<BrowserSiteDataClearResponse>(),
        Definition::read::<BrowserInstalledChromiumSource>(),
        Definition::read::<InstalledChromiumReading>(),
        Definition::read::<BrowserChromiumCannotStart>(),
        Definition::read::<BrowserChromiumReadResponse>(),
        Definition::read::<BrowserChromiumFetchResponse>(),
    ],
    constants: &[],
    method_tables: &[&BROWSER_METHOD_DESCRIPTORS],
};
