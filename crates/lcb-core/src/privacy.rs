//! Privacy filters operate on a projection, including native copies used for write-back.
//! Diagnostics contain only aggregate counts. Chat and attachment content is opaque.

use crate::{Diagnostic, Document};
use percent_encoding::percent_decode_str;
use serde_json::{Map, Value};
use std::{borrow::Cow, collections::BTreeSet};

/// Exclude configured credentials from a prepared document. The count covers every
/// changed slot, including native and projected copies of the same credential.
pub fn exclude_credentials(doc: &mut Document) {
    let mut count = strip_credentials(&mut doc.native);
    for entity in &mut doc.entities {
        let (context, hint) = match entity.kind.as_str() {
            "asset" | "artifact" | "message_part" | "tool_event" => continue,
            "preference" => (Field::Config, field(&entity.id, Field::Config)),
            "environment_variable" | "env_var" => {
                let name = entity.data["name"].as_str().unwrap_or(&entity.id);
                (Field::Config, field(name, Field::Env))
            }
            "message" | "conversation" | "revision_group" => (Field::Chat, Field::Config),
            _ => (Field::Config, Field::Config),
        };
        let changed = scrub(&mut entity.data, context, hint);
        if changed > 0 {
            doc.dirty.insert((entity.kind.clone(), entity.id.clone()));
            count += changed;
        }
    }
    if count > 0 {
        doc.diagnostics.push(
            Diagnostic::info(
                "credentials_excluded",
                "credentials",
                "Excluded authentication settings and their stored copies.",
            )
            .counted(count),
        );
    }
}

/// Remove credentials from structured settings or a native row. Returns the
/// number of changed fields. Unmodified encoded JSON retains its original bytes.
pub fn strip_credentials(value: &mut Value) -> usize {
    scrub(value, Field::Config, Field::Config)
}

// A preference can itself hold JSON text containing SQL rows with JSON columns.
// Preserve the original number of encoding layers on writes.
fn encoded(s: &mut String, visit: impl FnOnce(&mut Value) -> usize) -> Option<usize> {
    if !s.trim_start().starts_with(['{', '[', '"']) {
        return None;
    }
    let mut decoded = serde_json::from_str::<Value>(s).ok()?;
    let n = visit(&mut decoded);
    if n > 0 {
        *s = decoded.to_string();
    }
    Some(n)
}

// Unify snake_case, camelCase, HTTP names and versioned preference keys.
fn normalized(name: &str) -> Cow<'_, str> {
    let prefix = name.trim_end_matches(|ch: char| ch.is_ascii_digit());
    let name = if prefix.len() < name.len() {
        prefix.strip_suffix("_v").or_else(|| prefix.strip_suffix("_V")).unwrap_or(name)
    } else {
        name
    };
    if name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()) {
        return Cow::Borrowed(name);
    }
    Cow::Owned(
        name.bytes()
            .filter(u8::is_ascii_alphanumeric)
            .map(|b| b.to_ascii_lowercase() as char)
            .collect(),
    )
}

// User-authored JSON in these fields is data, even when it looks like settings.
fn opaque(name: &str) -> bool {
    matches!(name,
        "parts" | "partsjson" | "messageparts" | "messagepartrows" | "messageartifactrows"
        | "agentsessionmessagepart" | "agentsessiontooloutput" | "fragments" | "artifacts"
        | "rawpayload" | "attachments" | "files" | "assets" | "assetrows" | "annotations"
        | "manifest" | "businessentityrowids" | "providersorder" | "providergroupmap"
        | "preferenceskey" | "preferencekey" | "providergroupcollapsed" | "pinnedmodels"
        | "content" | "text" | "body" | "title" | "summary" | "description" | "translation"
        | "input" | "inputjson" | "output" | "arguments" | "tooloutput" | "toolevents" | "note"
        | "reasoning" | "reasoningsegmentsjson" | "inputschema" | "promptsystem" | "notes"
        | "preview" | "suggestions" | "extractedtext" | "quickmessages" | "quickphrases"
        | "name" | "id" | "displayname" | "originalid" | "modelid" | "providerid"
        | "conversationid" | "parentid" | "providerkey" | "modelkey" | "uri" | "path"
    ) || name.ends_with("prompt") || name.ends_with("template")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Config,
    Chat,
    ById,
    Headers,
    Env,
    Auth,
    Url,
    Secret,
    Keys,
    Account,
    Off,
    Login,
    Opaque,
}

impl Field {
    fn secret(self) -> bool {
        matches!(self, Self::Secret | Self::Keys | Self::Account)
    }

    fn pairs(self) -> bool {
        matches!(self, Self::Headers | Self::Env)
    }
}

fn field(key: &str, parent: Field) -> Field {
    // Provider and model IDs can be arbitrary strings, including the name
    // of a sensitive field (or of an opaque content field).
    if parent == Field::ById {
        return Field::Config;
    }
    // Most projected and raw transcript fields never carry configuration.
    // Dispatch the common ones without allocating normalized names per message.
    if parent == Field::Chat && matches!(key,
        "parts" | "parts_json" | "content" | "text" | "body" | "payload" | "translation"
        | "usage" | "last_usage" | "annotations" | "reasoning_segments_json" | "artifacts"
        | "id" | "original_id" | "model_id" | "provider_id" | "conversation_id" | "parent_id"
        | "group_id" | "subgroup_id" | "speaker_id" | "role" | "title" | "summary"
    ) {
        return Field::Opaque;
    }
    let name = normalized(key);
    let name = name.as_ref();
    if parent.pairs() {
        // A generic property called `key` is often an identifier. In a variable
        // name or HTTP header, a final KEY, TOKEN or SECRET component is sensitive.
        let last = key.trim().rsplit(['-', '_', '.'])
            .find(|part| !part.bytes().all(|b| b.is_ascii_digit())).unwrap_or("");
        if ["key", "keys", "token", "secret", "password", "passwd", "auth", "pat", "cookie", "authorization", "credential", "credentials"]
            .iter()
            .any(|word| last.eq_ignore_ascii_case(word))
            || matches!(name, "bearer" | "xauth" | "xapikey" | "googleapplicationcredentials" | "githubpat" | "xamzcredential")
        {
            return Field::Secret;
        }
    }
    match name {
        "providerconfigs" | "modeloverrides" => Field::ById,
        "messages" | "messagerows" | "chatmessages" | "conversations" | "conversationrows"
        | "messagenode" | "agentsessionmessage" | "presetmessages" => Field::Chat,
        "native" | "row" | "data" | "nodes" | "message" | "conversation"
            if parent == Field::Chat => Field::Chat,
        "modelsnapshot" | "modelsnapshotjson" | "provider" | "provideroverride" | "model"
        | "config" | "settings" | "extras" | "extrasjson" => Field::Config,
        "headers" | "header" | "customheaders" | "requestheaders" | "httpheaders" | "extraheaders"
        | "balanceheaders" | "headersjson" | "defaultheaders" | "authheaders" => Field::Headers,
        "env" | "envs" | "environment" | "environmentvariables" | "envvars" | "envjson"
        | "environmentvariablesjson" | "environmentvars" | "envvariables" | "envmap" => Field::Env,
        "oauth" | "auth" | "oauthclient" | "oauthstate" => Field::Auth,
        "apikeys" | "apikeylist" | "apikeysjson" => Field::Keys,
        "credential" | "credentials" | "oauthcredentials" | "oauthcredential" | "authconfig"
        | "serviceaccount" | "serviceaccountjson" | "encryptedenv" | "authcredentials"
        | "encryptedpassword" | "encryptedprivatekey" | "encryptedpassphrase"
        | "oauthcredentialsjson" | "credentialsjson" => Field::Account,
        "multikeyenabled" | "useserviceaccount" | "isloggedin" | "isauthorized" | "signedin"
        | "webserverenabled" | "newoauthsession" => Field::Off,
        "requireslogin" => Field::Login,
        "secret" | "token" | "bearer" | "authorization" | "proxyauthorization" | "cookie"
        | "cookies" | "cookiejar" | "setcookie" | "sessioncookie" | "sessionkey" | "privatekeyid"
        | "serviceaccountemail" | "pass" | "passwd" | "accesskey" | "accesskeysecret"
        | "appkey" | "appsecret" | "subscriptionkey" | "jwt" | "authkey"
        | "passtoken" | "idtoken" | "bearertoken" | "sessiontoken" | "securitytoken"
        | "backuppasswordverifier" | "authheader" | "xauth" | "xapikey" | "xtoken"
        | "keypem" | "p12base64" | "runtimeresumetoken" | "apikeymasked" | "authorizationtoken"
        | "proxyusername" | "globalproxyusername" | "apisecret" | "secretid" | "oauthtoken"
        | "authtokens" | "accesstokens" | "refreshtokens" | "logintoken" | "ssotoken"
        | "accesstokenkey" | "oauthsecret" | "signingkey" | "githubtoken" | "jwtsecret"
        | "harnessurl" | "harnesstailcataddress" | "bearerauth" | "basicauth"
        | "clientkey" | "sessionsecret" | "oauthaccesstoken" => Field::Secret,
        _ if ["apikey", "password", "passphrase", "privatekey", "accesstoken", "refreshtoken",
              "clientsecret", "secretaccesskey", "accesskeyid", "secretkey", "authtoken", "apitoken"]
            .iter().any(|suffix| name.ends_with(suffix)) => Field::Secret,
        _ if parent == Field::Chat => Field::Opaque,
        _ if name.ends_with("url") || name.ends_with("endpoint")
            || matches!(name, "balanceapipath" | "chatpath" | "chatcompletionspath" | "responsespath")
            || (parent == Field::Env && matches!(name, "httpproxy" | "httpsproxy" | "allproxy")) => Field::Url,
        _ if opaque(name) => Field::Opaque,
        _ => Field::Config,
    }
}

// RikkaHub stores Pair as first/second. Other native rows use name/value or key/value.
fn pair_field(map: &Map<String, Value>, parent: Field) -> Option<Field> {
    let label = if map.contains_key("second") {
        map.get("first")
    } else if map.contains_key("value") || map.contains_key("value_json") || map.contains_key("valueJson") {
        map.get("key").or_else(|| map.get("name"))
    } else {
        None
    };
    label.and_then(Value::as_str).map(|s| {
        let kind = field(s, parent);
        if kind == Field::Config && s.contains('_') && s.bytes().all(|b| !b.is_ascii_lowercase()) {
            // An isolated variable record (or its native copy) may be passed
            // without its enclosing environment collection.
            field(s, Field::Env)
        } else {
            kind
        }
    })
}

fn auth_scheme(value: &str) -> bool {
    let mut words = value.split_ascii_whitespace();
    words.next().is_some_and(|scheme| {
        ["Bearer", "Basic", "Digest", "AWS4-HMAC-SHA256"].iter().any(|s| scheme.eq_ignore_ascii_case(s))
    }) && words.next().is_some()
}

fn sensitive_line(line: &str, parent: Field) -> bool {
    let separator = if parent == Field::Env { '=' } else { ':' };
    line.split_once(separator).is_some_and(|(name, value)| {
        field(name.trim(), parent).secret() || (parent == Field::Headers && auth_scheme(value))
    })
}

fn sensitive_entry(item: &Value, parent: Field) -> bool {
    match item {
        Value::Object(map) => pair_field(map, parent).is_some_and(Field::secret)
            || (parent == Field::Headers && map.get("value").or_else(|| map.get("second"))
                .and_then(Value::as_str).is_some_and(auth_scheme)),
        Value::Array(pair) if pair.len() == 2 => pair[0].as_str().is_some_and(|s| field(s, parent).secret())
            || (parent == Field::Headers && pair[1].as_str().is_some_and(auth_scheme)),
        Value::String(s) => sensitive_line(s, parent),
        _ => false,
    }
}

fn strip_url(s: &mut String) -> usize {
    let mut n = 0;
    if let Some(start) = s.find("://").map(|i| i + 3) {
        let authority = s[start..].split(['/', '?', '#']).next().unwrap_or("");
        if let Some(end) = authority.rfind('@') {
            s.replace_range(start..=start + end, "");
            n += 1;
        }
    }
    if let Some((base, query)) = s.split_once('?') {
        let (query, fragment) = query.split_at(query.find('#').unwrap_or(query.len()));
        let sensitive = |param: &str| {
            let Some((name, _)) = param.split_once('=') else { return false };
            let name = percent_decode_str(name).decode_utf8_lossy();
            matches!(normalized(&name).as_ref(), "key" | "sig" | "signature" | "xamzsignature"
                     | "xamzcredential" | "xamzsecuritytoken" | "xgoogsignature" | "auth")
                || field(&name, Field::Config).secret()
        };
        if query.split('&').any(sensitive) {
            let mut clean = String::from(base);
            let mut separator = '?';
            for param in query.split('&') {
                if sensitive(param) {
                    n += 1;
                } else {
                    clean.push(separator);
                    clean.push_str(param);
                    separator = '&';
                }
            }
            clean.push_str(fragment);
            *s = clean;
        }
    }
    n
}

fn scrub(value: &mut Value, context: Field, hint: Field) -> usize {
    // Keep required native fields type-correct. Some search services require a
    // string apiKey even when unconfigured, and SQLite stores api_keys as JSON text.
    match context {
        Field::Opaque => return 0,
        Field::Secret | Field::Account | Field::Keys => {
            if value.is_null() {
                return 0;
            }
            let empty = match (context, &*value) {
                (Field::Keys, Value::String(_)) => Value::String("[]".into()),
                (Field::Keys, _) => Value::Array(Vec::new()),
                (Field::Secret | Field::Account, Value::String(_)) => Value::String(String::new()),
                _ => Value::Null,
            };
            if *value == empty {
                return 0;
            }
            *value = empty;
            return 1;
        }
        Field::Off | Field::Login if value.is_boolean() => {
            let new = context == Field::Login;
            let changed = value.as_bool() != Some(new);
            *value = Value::Bool(new);
            return usize::from(changed);
        }
        _ => {}
    }
    let mut n = 0;
    match value {
        Value::String(s) => {
            if let Some(changed) = encoded(s, |v| scrub(v, context, hint)) {
                return changed;
            }
            if context == Field::Auth && !s.is_empty() {
                s.clear();
                return 1;
            }
            if context == Field::Url {
                return strip_url(s);
            }
            if context.pairs() && s.lines().any(|line| sensitive_line(line, context)) {
                *s = s.split_inclusive('\n').filter(|line| {
                    let drop_line = sensitive_line(line, context);
                    n += usize::from(drop_line);
                    !drop_line
                }).collect();
            }
        }
        Value::Array(items) if context.pairs() && items.len() == 2 && items[0].as_str()
            .is_some_and(|name| !name.contains(['=', ':']) && field(name, context).secret()) => {
            items.clear();
            return 1;
        }
        Value::Array(items) => items.retain_mut(|item| {
            if context.pairs() && sensitive_entry(item, context) {
                n += 1;
                return false;
            }
            // Some client versions store a list rather than an ID-keyed map.
            let child_context = if context == Field::ById { Field::Config } else { context };
            n += scrub(item, child_context, hint);
            true
        }),
        Value::Object(map) => {
            let pair = if matches!(context, Field::ById | Field::Chat) {
                None
            } else {
                pair_field(map, context)
            };
            let row = pair.filter(|kind| *kind != Field::Config).unwrap_or(hint);
            let keyed = map.contains_key("key");
            map.retain(|key, child| {
                if child.is_null() || (context == Field::Chat && child.is_number()) {
                    return true;
                }
                let kind = match key.as_str() {
                    "value" | "value_json" | "valueJson" | "second" | "raw_value" | "original_value"
                        if row != Field::Config => row,
                    // These are the names of the pair's fields, not environment variables.
                    "name" | "key" | "first" if pair.is_some() && child.is_string() => Field::Opaque,
                    "enabled" if context == Field::Auth => Field::Off,
                    "sessionId" | "session_id" | "key" | "access" | "refresh" if context == Field::Auth => Field::Secret,
                    "native" | "payload" | "raw" if row.pairs() => row,
                    "native" | "payload" | "raw" if row.secret() => {
                        n += scrub_copy(child, row);
                        return true;
                    }
                    _ => field(key, context),
                };
                // An account object is an optional member of its provider, not
                // a partial signed-in account. SQL/portable preference rows, on
                // the other hand, must keep their value slot even when cleared.
                if (context.pairs() && kind.secret())
                    || (kind == Field::Account && row != Field::Account)
                    || (context == Field::Headers && child.as_str().is_some_and(auth_scheme)) {
                    n += 1;
                    return false;
                }
                // A SQL preference may store a JSON-quoted scalar. Clear the
                // decoded string, not the surrounding serialization layer.
                if keyed && kind == Field::Secret && matches!(key.as_str(), "value" | "value_json" | "valueJson") {
                    if let Value::String(s) = child {
                        if let Some(changed) = encoded(s, |v| scrub(v, kind, Field::Config)) {
                            n += changed;
                            return true;
                        }
                    }
                }
                let nested_hint = match key.as_str() {
                    "native" | "row" | "data" | "payload" => row,
                    _ => Field::Config,
                };
                n += scrub(child, kind, nested_hint);
                true
            });
        }
        _ => {}
    }
    n
}

// Distinguish a native preference row from a copy of just its value. In
// particular, an account value can itself be an object with arbitrary fields.
fn scrub_copy(value: &mut Value, kind: Field) -> usize {
    if let Value::String(s) = value {
        if let Some(n) = encoded(s, |decoded| scrub_copy(decoded, kind)) {
            return n;
        }
    }
    if ["value", "value_json", "valueJson", "row", "payload"].iter().any(|k| value.get(*k).is_some()) {
        scrub(value, Field::Config, kind)
    } else {
        scrub(value, kind, Field::Config)
    }
}

// Kelivo/Cuplivo BackupPortability: these preferences and extension records
// identify a device, confer access to its files, or schedule work on it.
fn device_only(key: &str) -> bool {
    matches!(key,
        "backup_encryption_enabled_v1" | "backup_encryption_algorithm_v1"
        | "backup_auto_enabled_v1" | "backup_auto_destination_v1"
        | "backup_auto_last_destination_v1" | "backup_auto_local_dir_v1"
        | "backup_auto_local_bookmark_v1" | "backup_auto_local_retention_v1"
        | "backup_password_forget_pending_v1" | "backup_password_remember_manual_v1"
        | "backup_password_verifier_v1" | "backup_install_id_v1"
        | "backup_outstanding_partial_v1" | "backup_reminder_last_backup_at_v1"
        | "desktop_scheduled_tasks_v1" | "scheduled_task_results_v1"
        | "environment_state_v1" | "environment_disk_usage_v1"
        | "environment_rootfs_selection_v1" | "environment_proot_options_v1"
        | "environment_native_shell_path_v1" | "pending_chat_image_copies_v1"
        | "pending_chat_image_removal_v1" | "externalMounts" | "external_mounts"
        | "composerDraft" | "composerNewEntry" | "composerShareReceipt" | "composerPrivateFile"
        | "sync_pairing_v1" | "sync_paired_devices_v1" | "sync_device_id_v1" | "sync_peers_v1"
    )
}

// Only descend through known settings/row carriers: a JSON-looking prompt,
// draft body or attachment must not be treated as a permission object.
fn carrier<'a>(key: &str, parent: &'a str) -> Option<&'a str> {
    match key {
        "workspaces_v1" | "workspaces" => Some("workspace"),
        "assistants_v1" | "assistants" | "assistant_rows" => Some("assistant"),
        "conversations" | "conversation_rows" => Some("conversation"),
        "extension_entity_rows" | "extensions" => Some("extension"),
        "preference_rows" | "preferences" | "chat_storage_meta_rows" => Some("preference"),
        "settings" | "tables" | "rows" | "manifest" => Some("store"),
        "businessEntityRowIds" | "business_entity_row_ids" => Some("row_ids"),
        "native" | "row" | "payload" | "data" | "value" | "extras" | "extras_json" | "extrasJson" | "config" => Some(parent),
        _ => None,
    }
}

fn device_record(value: &Value) -> bool {
    ["kind", "key", "source", "extension_kind"].iter().any(|key| {
        value.get(*key).and_then(Value::as_str).is_some_and(device_only)
    }) || ["native", "row", "payload"].iter().any(|key| value.get(*key).is_some_and(device_record))
}

#[derive(Default)]
struct Workspaces {
    managed: BTreeSet<String>,
    linked: BTreeSet<String>,
}

impl Workspaces {
    // Discover bindings before editing references, independently of row order.
    // A linked native copy must never be revived by its projected counterpart.
    fn index(&mut self, value: &Value, scope: &str, id: Option<&str>) {
        match value {
            Value::String(s) if s.trim_start().starts_with(['{', '[', '"']) => {
                if let Ok(v) = serde_json::from_str::<Value>(s) {
                    self.index(&v, scope, id);
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.index(item, scope, id);
                }
            }
            Value::Object(map) => {
                let scope = row_scope(value, scope);
                let id = if scope == "workspace" {
                    let id = id.or_else(|| map.get("id")?.as_str());
                    if let Some(id) = id {
                        let ids = if value["kind"] == "linked" {
                            &mut self.linked
                        } else {
                            &mut self.managed
                        };
                        if !ids.contains(id) {
                            ids.insert(id.to_owned());
                        }
                    }
                    id
                } else {
                    None
                };
                for (key, child) in map {
                    if let Some(next @ ("workspace" | "store" | "preference" | "extension")) = carrier(key, scope) {
                        self.index(child, next, id);
                    }
                }
            }
            _ => {}
        }
    }

    fn missing(&self, id: &str) -> bool {
        !self.managed.contains(id) || self.linked.contains(id)
    }

    fn drop_row(&self, value: &Value, scope: &str) -> bool {
        match row_scope(value, scope) {
            "workspace" => value["kind"] == "linked"
                || value["id"].as_str().is_some_and(|id| self.linked.contains(id)),
            "extension" | "preference" => device_record(value),
            _ => false,
        }
    }

    fn clean(&self, value: &mut Value, scope: &str) -> usize {
        let mut n = 0;
        match value {
            Value::String(s) => return encoded(s, |v| self.clean(v, scope)).unwrap_or(0),
            Value::Array(items) => items.retain_mut(|item| {
                if self.drop_row(item, scope) {
                    n += 1;
                    return false;
                }
                n += self.clean(item, scope);
                true
            }),
            Value::Object(_) => {
                let scope = row_scope(value, scope);
                let map = value.as_object_mut().unwrap();
                let dangling = ["workspace.id", "workspaceId", "workspace_id"].iter().any(|key| {
                    map.get(*key).is_some_and(|id| !id.is_null() && id.as_str().is_none_or(|id| self.missing(id)))
                });
                map.retain(|key, child| {
                    let remove = match key.as_str() {
                        "tools.permission_mode" | "workspace.allowAll" | "toolsPermissionMode"
                        | "tools_permission_mode" | "workspaceAllowAll" | "workspace_allow_all" => true,
                        "subagent.escalation.cap" => child.as_bool() == Some(true),
                        "workspace.id" | "workspaceId" | "workspace_id" | "workspace.cwd"
                        | "workspaceCwd" | "workspace_cwd" | "workspace.tools_used"
                        | "workspaceToolsUsed" | "workspace_tools_used" => dangling,
                        "defaultWorkspaceId" | "default_workspace_id" => {
                            child.as_str().is_some_and(|id| self.missing(id))
                        }
                        "hostPath" | "host_path" | "lastUsedAt" | "last_used_ms" | "last_used_at"
                        | "last_used_us" | "last_used_raw" => {
                            scope == "workspace" && !child.is_null()
                        }
                        _ => device_only(key),
                    };
                    if remove {
                        n += 1;
                        return false;
                    }
                    if scope == "row_ids" {
                        if key == "workspaces_v1" {
                            if let Some(ids) = child.as_array_mut() {
                                ids.retain(|v| {
                                    let removed = v.as_str().is_some_and(|id| self.linked.contains(id));
                                    n += usize::from(removed);
                                    !removed
                                });
                            }
                        }
                    } else if let Some(next) = carrier(key, scope) {
                        n += self.clean(child, next);
                    }
                    true
                });
            }
            _ => {}
        }
        n
    }
}

fn row_scope<'a>(value: &Value, scope: &'a str) -> &'a str {
    match scope {
        "extension" if value["kind"] == "workspace" || value["key"] == "workspace" => "workspace",
        "preference" if value["key"] == "workspaces_v1" => "workspace",
        _ => scope,
    }
}

/// Apply the Kelivo-family device policy to the projected target, not the
/// source. Both the old allow-all flag and its replacement confer a grant.
/// A portable workspace keeps its binding, relative directory and tool history.
pub fn remove_device_grants(doc: &mut Document) {
    let mut workspaces = Workspaces::default();
    workspaces.index(&doc.native, "store", None);
    for e in &doc.entities {
        match e.kind.as_str() {
            "workspace" => workspaces.index(&e.data, "workspace", Some(&e.id)),
            "preference" if e.id == "workspaces_v1" => workspaces.index(&e.data, "workspace", None),
            "extension" => workspaces.index(&e.data, "extension", None),
            _ => {}
        }
    }
    let mut count = workspaces.clean(&mut doc.native, "store");
    doc.entities.retain_mut(|e| {
        let scope = match e.kind.as_str() {
            "preference" if e.id == "workspaces_v1" => "workspace",
            "preference" if field(&e.id, Field::Config) == Field::Opaque => return true,
            kind @ ("workspace" | "assistant" | "conversation" | "preference" | "extension") => kind,
            kind if device_only(kind) => kind,
            _ => return true,
        };
        let remove = device_only(scope)
            || (matches!(scope, "preference" | "extension") && device_only(&e.id))
            || (scope == "workspace" && workspaces.linked.contains(&e.id))
            || workspaces.drop_row(&e.data, scope);
        let n = if remove { 1 } else { workspaces.clean(&mut e.data, scope) };
        if n > 0 {
            doc.dirty.insert((e.kind.clone(), e.id.clone()));
            count += n;
        }
        !remove
    });
    if count > 0 {
        doc.diagnostics.push(Diagnostic::loss(
            "device_grants_removed", "permissions",
            "Device-only state, permissions and invalid workspace bindings cannot be restored.",
        ).counted(count));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Blob, Entity, Severity};
    use serde_json::json;

    fn decode(v: &Value) -> Value {
        serde_json::from_str(v.as_str().unwrap()).unwrap()
    }

    #[test]
    fn already_clean_settings_are_unchanged() {
        let mut doc = Document::new("cuplivo");
        let native = json!({
            "manifest":{"secretsIncluded":true, "businessEntityRowIds":{"providers":["token"]}},
            "settings":{
                "provider_group_map_v1":"{ \"password\" : \"group\" }",
                "providers_order_v1":["token", "password"],
                "prompt":"{\"token\":\"example\"}", "showTokenUsage":true,
                "maxTokens":12, "tokenLimit":48, "credentials":null, "apiKeys":[],
                "apiKey":"", "multiKeyEnabled":false,
                "customHeaders":[{"name":"X-Option", "value":"standard"}],
                "env":{"LANG":"C", "MAX_TOKENS":"123"}
            }
        });
        doc.native = native.clone();
        exclude_credentials(&mut doc);
        assert!(doc.diagnostics.is_empty());
        assert_eq!(doc.native, native);
    }

    #[test]
    fn credentials_inside_nested_settings_and_sql_columns() {
        let providers = json!({"p": {
            "apiKey": "hidden-1", "apiKeys": [{"key":"hidden-2"}], "multiKeyEnabled": true,
            "oauthProvider": "chatgpt", "oauthCredentials": {"accessToken":"hidden-3", "sessionId":"hidden-4"},
            "models": [{"modelId":"custom", "providerOverride":{"api_key":"hidden-5"}}],
            "serviceAccountJson": "opaque-hidden-6", "maxTokens": 200, "tokenizer": "normal"
        }});
        let mut value = json!({
            "settings": {"provider_configs_v1": providers.to_string(), "global_proxy_password_v1":"hidden-7"},
            "cache": json!({"state": json!({"credential":{"refresh_token":"hidden-8"}}).to_string()}).to_string(),
            "user_provider": [{"api_keys": "[\"hidden-9\"]", "auth_config": "hidden-10", "order_key":"o"}],
            "ssh_config": json!({"host":"h", "encryptedPrivateKey":"hidden-11",
                "jumpHost":{"encryptedPassword":"hidden-12", "encryptedPassphrase":"hidden-13"}}).to_string(),
            "s3Config": {"accessKeyId":"hidden-14", "secretAccessKey":"hidden-15", "bucket":"objects"},
            "unchanged": "  { \"totalTokens\": 42, \"apiKey\": \"\" }  "
        });
        assert!(strip_credentials(&mut value) > 0);
        assert!(!value.to_string().contains("hidden-"));
        let p = &decode(&value["settings"]["provider_configs_v1"])["p"];
        assert_eq!(p["apiKey"], "");
        assert_eq!(p["apiKeys"], json!([]));
        assert_eq!(p["multiKeyEnabled"], false);
        assert_eq!(p["oauthProvider"], "chatgpt");
        assert!(p.get("oauthCredentials").is_none());
        assert_eq!(p["maxTokens"], 200);
        assert_eq!(p["tokenizer"], "normal");
        assert_eq!(p["models"][0]["modelId"], "custom");
        assert_eq!(decode(&decode(&value["cache"])["state"]), json!({}));
        assert_eq!(value["user_provider"][0]["api_keys"], "[]");
        assert_eq!(value["user_provider"][0]["order_key"], "o");
        assert_eq!(decode(&value["ssh_config"])["host"], "h");
        assert_eq!(value["s3Config"]["bucket"], "objects");
        assert_eq!(value["unchanged"], "  { \"totalTokens\": 42, \"apiKey\": \"\" }  ");
        assert_eq!(strip_credentials(&mut value), 0);
    }

    #[test]
    fn header_and_environment_shape_is_preserved_for_public_entries() {
        let mut value = json!({
            "headers": {"Cookie":"hidden-1", "x-API-key":"hidden-2", "Accept":"application/json"},
            "customHeaders": [
                {"name":"AUTHORIZATION", "value":"hidden-3"}, {"key":"X-Auth-Token", "value":"hidden-4"},
                {"first":"Proxy-Authorization", "second":"hidden-5"}, ["Set-Cookie", "hidden-6"],
                {"first":"X-Version", "second":"123"}
            ],
            "balanceHeaders": "Authorization: hidden-7\r\nAccept: text/plain\r\n",
            "environment_variables_v1": json!([
                {"name":"GITHUB_TOKEN", "value":"hidden-8"}, {"name":"LANG", "value":"zh_CN"}
            ]).to_string(),
            "env": {"ANTHROPIC_API_KEY":"hidden-9", "AWS_SECRET_ACCESS_KEY":"hidden-10", "PORT":"8080"},
            "envVars": ["DB_PASSWORD=hidden-11", "EDITOR=vi"],
            "headers_json": json!({"X-Subscription-Key":"hidden-12", "Content-Type":"text/plain"}).to_string(),
            "tokenUsage": 55, "keys": ["k"], "provider_key":"p", "key":"id"
        });
        assert_eq!(strip_credentials(&mut value), 12);
        assert!(!value.to_string().contains("hidden-"));
        assert_eq!(value["headers"], json!({"Accept":"application/json"}));
        assert_eq!(value["customHeaders"], json!([{"first":"X-Version", "second":"123"}]));
        assert_eq!(value["balanceHeaders"], "Accept: text/plain\r\n");
        assert_eq!(decode(&value["environment_variables_v1"]), json!([{"name":"LANG", "value":"zh_CN"}]));
        assert_eq!(value["env"], json!({"PORT":"8080"}));
        assert_eq!(value["envVars"], json!(["EDITOR=vi"]));
        assert_eq!(decode(&value["headers_json"]), json!({"Content-Type":"text/plain"}));
        assert_eq!(value["provider_key"], "p");
        assert_eq!(value["key"], "id");
        assert_eq!(strip_credentials(&mut value), 0);
    }

    #[test]
    fn endpoint_redaction_preserves_non_auth_parameters_and_paths() {
        let mut v = json!({
            "base_url":"https://user:hidden@server.example:9000/v1?lang=中文&%61pi_key=hidden&ver=2#section",
            "url":"https://example.org?token=hidden",
            "proxyUrl":"socks5://hidden@127.0.0.1:1234/",
            "tokenEndpoint":"https://auth.example/token", "max_tokens": 500
        });
        assert_eq!(strip_credentials(&mut v), 4);
        assert_eq!(v["base_url"], "https://server.example:9000/v1?lang=中文&ver=2#section");
        assert_eq!(v["proxyUrl"], "socks5://127.0.0.1:1234/");
        assert_eq!(v["url"], "https://example.org");
        assert_eq!(v["tokenEndpoint"], "https://auth.example/token");
        assert_eq!(v["max_tokens"], 500);
    }

    #[test]
    fn credentials_in_cached_preferences_and_model_snapshots_are_scrubbed() {
        let mut doc = Document::new("source");
        let env = json!([{"name":"ACME_SECRET_2", "value":"hidden-env"}, {"name":"MODE", "value":"safe"}]);
        doc.push(Entity::new("preference", "environment_variables_v1", json!({
            "value":env.to_string(), "native":json!(env.to_string()).to_string()
        }))).unwrap();
        let snapshot = json!({"maxTokens":10, "customHeaders":[{"first":"X-App", "second":"Bearer hidden-auth"}]});
        let parts = json!([{"kind":"text", "text":r#"{"password":"example"}"#}]);
        doc.push(Entity::new("message", "m", json!({
            "model_snapshot":snapshot, "parts":parts,
            "native":{"messages":json!([{"modelSnapshot":snapshot, "parts":parts}]).to_string()}
        }))).unwrap();
        doc.native = json!({"settings":{"provider_configs_v1":json!({
            "content":{"apiKey":"hidden-provider"}, "token":{"name":"kept", "apiKey":"hidden-2"}
        }).to_string()}, "cache":{"oauth":{"accessToken":"hidden-access", "clientSecret":"hidden-client",
            "enabled":true, "tokenEndpoint":"https://host/token"}}});
        exclude_credentials(&mut doc);
        let pref = &doc.entities[0].data;
        assert_eq!(decode(&pref["value"]), json!([{"name":"MODE", "value":"safe"}]));
        assert_eq!(decode(&decode(&pref["native"])), decode(&pref["value"]));
        let message = &doc.entities[1].data;
        assert_eq!(message["parts"], parts);
        assert_eq!(decode(&message["native"]["messages"])[0]["parts"], parts);
        assert_eq!(message["model_snapshot"], json!({"maxTokens":10, "customHeaders":[]}));
        assert_eq!(decode(&doc.native["settings"]["provider_configs_v1"])["token"]["name"], "kept");
        assert_eq!(doc.native["cache"]["oauth"]["enabled"], false);
        assert!(!doc.native.to_string().contains("hidden-"));
        assert!(!serde_json::to_string(&doc.entities).unwrap().contains("hidden-"));
    }

    #[test]
    fn remove_launch_secrets_and_credential_variables_only() {
        let mut doc = Document::new("cuplivo");
        let capability = json!({
            "harnessUrl":"https://private.example/unlisted", "harnessTailcatAddress":"opaque",
            "harness_auto_open_assistant_id_v1":"a"
        });
        doc.push(Entity::new("assistant", "a", json!({"native":capability}))).unwrap();
        for name in ["GITHUB_TOKEN", "LANG"] {
            let variable = json!({"name":name, "value":"configured"});
            doc.push(Entity::new("environment_variable", name, json!({
                "name":name, "value":"configured", "native":variable
            }))).unwrap();
        }
        exclude_credentials(&mut doc);
        let restored = &doc.entities[0].data["native"];
        assert_eq!(restored["harnessUrl"], "");
        assert_eq!(restored["harnessTailcatAddress"], "");
        assert_eq!(restored["harness_auto_open_assistant_id_v1"], "a");
        assert_eq!(doc.entities[1].data["value"], "");
        assert_eq!(doc.entities[1].data["native"]["value"], "");
        assert_eq!(doc.entities[2].data["value"], "configured");
        assert_eq!(doc.entities[2].data["native"]["value"], "configured");
        assert_eq!(doc.diagnostics[0].count, 4);
    }

    #[test]
    fn both_document_views_are_clean_but_messages_prompts_and_assets_are_opaque() {
        let mut doc = Document::new("source");
        let body = r#"{ "apiKey": "quoted", "tools.permission_mode": "fullAccess" }"#;
        let message = json!({
            "parts":[{"kind":"text", "text":body}, {"kind":"tool", "input_json":body,
                "output":[{"kind":"file", "uri":"https://file?token=quoted"}]}],
            "native":{"content":body, "parts_json":body}, "translation":body, "usage":{"totalTokens":42}
        });
        doc.native = json!({"settings":{"providers":[{"apiKey":"hidden-doc"}]},
            "tables":{"preference_rows":[{"key":"global_proxy_password_v1", "value":"\"hidden-sql\""}]}});
        doc.push(Entity::new("message", "msg", message.clone())).unwrap();
        doc.push(Entity::new("provider", "p", json!({"api_key":"hidden-provider", "native":{
            "payload":json!({"apiKey":"hidden-copy"}).to_string()}}))).unwrap();
        doc.push(Entity::new("preference", "global_proxy_password_v1", json!({
            "value":"hidden-pref", "native":{"value":"hidden-duplicate"}}))).unwrap();
        doc.push(Entity::new("assistant", "a", json!({"system_prompt":body,
            "native":{"presetMessages":[{"content":body}], "customHeaders":{"Authorization":"hidden-header"}}
        }))).unwrap();
        doc.add_asset("file", "upload/data.json", Blob::from(body.as_bytes().to_vec())).unwrap();
        let asset = doc.find("asset", "file").unwrap().data.clone();
        exclude_credentials(&mut doc);
        assert_eq!(doc.find("message", "msg").unwrap().data, message);
        assert_eq!(doc.find("assistant", "a").unwrap().data["system_prompt"], body);
        assert_eq!(doc.find("assistant", "a").unwrap().data["native"]["presetMessages"][0]["content"], body);
        assert_eq!(doc.find("asset", "file").unwrap().data, asset);
        assert_eq!(doc.assets["file"].bytes().unwrap(), body.as_bytes());
        assert!(!doc.native.to_string().contains("hidden-"));
        for e in &doc.entities {
            assert!(!e.data.to_string().contains("hidden-"));
        }
        assert_eq!(doc.dirty.len(), 3);
        assert_eq!(doc.diagnostics.len(), 1);
        assert_eq!(doc.diagnostics[0].severity, Severity::Info);
        assert_eq!(doc.diagnostics[0].count, 7);
        assert!(!serde_json::to_string(&doc.diagnostics).unwrap().contains("hidden-"));
        exclude_credentials(&mut doc);
        assert_eq!(doc.diagnostics.len(), 1);
    }

    #[test]
    fn portable_bindings_survive_but_local_grants_and_dangling_bindings_do_not() {
        let mut doc = Document::new("source");
        let linked = json!({"id":"link", "kind":"linked", "hostPath":"/private"});
        let managed = json!({"id":"work", "kind":"managed", "hostPath":"/private", "lastUsedAt":"yesterday",
            "shellNeedsApproval":true, "disabledTools":["network"], "defaultCwd":"relative"});
        let extras = json!({"workspace.id":"work", "workspace.cwd":"sub", "workspace.tools_used":true,
            "tools.permission_mode":"fullAccess", "workspace.allowAll":true,
            "subagent.escalation.cap":true, "skills.ids":["portable"]});
        let bindings = json!({"workspace.id":"work", "workspace.cwd":"sub", "workspace.tools_used":true,
            "skills.ids":["portable"]});
        doc.native = json!({
            "settings": {"workspaces_v1":json!([linked, managed]).to_string(), "assistants_v1":
                json!([{"defaultWorkspaceId":"link", "name":"kept"}]).to_string(),
                "backup_auto_local_bookmark_v1":"/private", "sidebar_sync_entry_v1":true},
            "tables": {"extension_entity_rows":[{"kind":"externalMounts", "id":"device"},
                {"kind":"workspace", "id":"link", "payload":linked.to_string()},
                {"kind":"workspace", "id":"work", "payload":managed.to_string()}],
                "chat_storage_meta_rows":[{"key":"pending_chat_image_removal_v1"}, {"key":"version"}],
                "conversation_rows":[{"extras_json":extras.to_string()}]},
            "manifest":{"businessEntityRowIds":{"workspaces_v1":["link","work"]}}
        });
        doc.push(Entity::new("conversation", "bound", json!({"extras":extras, "workspace_id":"work",
            "native":{"extras_json":extras.to_string()}}))).unwrap();
        doc.push(Entity::new("conversation", "dangling", json!({"workspace_id":"link", "extras":{
            "workspace.id":"link", "workspace.cwd":"/private", "workspace.tools_used":true,
            "workspace.allowAll":true, "tools.permission_mode":"fullAccess", "prompt.system":"unchanged"}
        }))).unwrap();
        doc.push(Entity::new("conversation", "missing", json!({"extras":{"workspace.id":"gone",
            "workspace.cwd":"old", "workspace.tools_used":true}}))).unwrap();
        doc.push(Entity::new("assistant", "a", json!({"default_workspace_id":"link",
            "native":{"defaultWorkspaceId":"link"}}))).unwrap();
        doc.push(Entity::new("workspace", "link", json!({"native":{"payload":linked.to_string()}}))).unwrap();
        doc.push(Entity::new("workspace", "work", json!({"host_path":"/private", "native":managed}))).unwrap();
        doc.push(Entity::new("preference", "backup_auto_local_dir_v1", json!({"value":"/private"}))).unwrap();
        doc.push(Entity::new("extension", "draft", json!({"native":{"kind":"composerDraft"}}))).unwrap();
        remove_device_grants(&mut doc);
        assert!(doc.find("workspace", "link").is_none());
        assert!(doc.find("extension", "draft").is_none());
        assert!(doc.find("preference", "backup_auto_local_dir_v1").is_none());
        assert!(doc.dirty.contains(&("workspace".into(), "link".into())));
        let ws = &doc.find("workspace", "work").unwrap().data;
        assert!(ws.get("host_path").is_none());
        assert_eq!(ws["native"]["disabledTools"], json!(["network"]));
        assert_eq!(ws["native"]["shellNeedsApproval"], true);
        assert_eq!(doc.find("assistant", "a").unwrap().data, json!({"native":{}}));
        let bound = &doc.find("conversation", "bound").unwrap().data;
        assert_eq!(bound["extras"], bindings);
        assert_eq!(decode(&bound["native"]["extras_json"]), bindings);
        assert_eq!(doc.find("conversation", "dangling").unwrap().data,
            json!({"extras":{"prompt.system":"unchanged"}}));
        assert_eq!(doc.find("conversation", "missing").unwrap().data, json!({"extras":{}}));
        assert!(!doc.native.to_string().contains("/private"));
        assert_eq!(doc.native["settings"]["sidebar_sync_entry_v1"], true);
        assert_eq!(decode(&doc.native["settings"]["assistants_v1"]), json!([{"name":"kept"}]));
        assert_eq!(decode(&doc.native["settings"]["workspaces_v1"]), json!([ws["native"]]));
        assert_eq!(doc.native["manifest"]["businessEntityRowIds"]["workspaces_v1"], json!(["work"]));
        let tables = &doc.native["tables"];
        assert_eq!(tables["chat_storage_meta_rows"], json!([{"key":"version"}]));
        assert_eq!(tables["extension_entity_rows"].as_array().unwrap().len(), 1);
        assert_eq!(decode(&tables["conversation_rows"][0]["extras_json"]), bindings);
        assert_eq!(doc.diagnostics[0].severity, Severity::Loss);
        remove_device_grants(&mut doc);
        assert_eq!(doc.diagnostics.len(), 1);
    }
}
