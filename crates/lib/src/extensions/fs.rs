//! Filesystem-tool bundle — read, write, edit, and read-only search.

use crate::extension::instance::{ExtensionInstance, InstantiateFuture, ScopeCtx};
use crate::extension::manifest::ExtensionManifest;
use crate::extension::{Extension, ExtensionRef, HookKind};
use crate::tools::{EditFile, ReadFile, WriteFile};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::tools::{Glob, Grep};
use std::sync::Arc;

pub struct FsExtension;

impl Extension for FsExtension {
    fn name(&self) -> &'static str {
        "fs"
    }

    fn supported_hooks(&self) -> &[HookKind] {
        &[HookKind::Tool]
    }

    fn manifest(&self) -> ExtensionManifest {
        ExtensionManifest {
            name: self.name().to_string(),
            extension_ref: ExtensionRef::builtin(self.name()),
            supported_hooks: vec![HookKind::Tool],
            required_capabilities: Vec::new(),
            requested_capabilities: Vec::new(),
            provides_capabilities: Vec::new(),
        }
    }

    fn instantiate<'a>(&'a self, _scope_ctx: ScopeCtx<'a>) -> InstantiateFuture<'a> {
        let manifest = self.manifest();
        Box::pin(async move { Ok(Arc::new(FsInstance { manifest }) as Arc<dyn ExtensionInstance>) })
    }
}

struct FsInstance {
    manifest: ExtensionManifest,
}

impl ExtensionInstance for FsInstance {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn tools(&self) -> Vec<Arc<dyn crate::tool::Tool>> {
        vec![
            Arc::new(ReadFile),
            Arc::new(WriteFile),
            Arc::new(EditFile),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Arc::new(Glob),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Arc::new(Grep),
        ]
    }
}

#[cfg(test)]
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod tests {
    use super::*;
    use crate::config::{AgentConfig, SecurityConfig};
    use crate::grants::{Allowlist, FsGrant, ShellGrant, merge_legacy_security};
    use crate::test_support::{fresh_session, tool_context};
    use crate::tool::{Tool, ToolPolicyRegistry, ToolRegistry};
    use serde_json::json;
    use std::{fs, os::unix::fs::symlink};

    #[tokio::test]
    async fn fs_search_resolves_named_policies_under_the_shared_ceiling() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let work = root.join("work");
        fs::create_dir(&work).unwrap();
        fs::write(work.join("file.txt"), "needle\n").unwrap();
        fs::write(root.join("other.txt"), "needle\n").unwrap();
        let sec: SecurityConfig = serde_yaml::from_str(&format!(
            "tool_policies:\n  read_file:\n    grants:\n      fs:\n        allow_read: []\n  glob:\n    grants:\n      fs:\n        allow_read: [{}]\n  grep:\n    timeout: 5\n",
            json!(root)
        ))
        .unwrap();
        let policies = ToolPolicyRegistry::new(merge_legacy_security(
            sec.tool_policies.clone().unwrap(),
            &sec,
        ));
        let (_, session) = fresh_session().await;
        let mut ctx = tool_context(session, Arc::new(ToolRegistry::new()));
        ctx.agent_grants = serde_yaml::from_str(&format!(
            "read_file:\n  fs:\n    allow_read: []\nglob:\n  fs:\n    allow_read: [{}]\n",
            json!(root)
        ))
        .unwrap();
        // A Worker shares its owning Agent's capability ceiling; its template
        // chooses tool names, not a separate filesystem grant.
        ctx.agent_capabilities = serde_yaml::from_str(&format!(
            "fs:\n  allow_read: [{}]\n  allow_write: []\n",
            json!(work)
        ))
        .unwrap();
        for (tool, path, pattern, allowed) in [
            (&Glob as &dyn Tool, work.join("file.txt"), "*.txt", true),
            (&Glob, root.join("other.txt"), "*.txt", false),
            (&Grep, work.join("file.txt"), "needle", false),
        ] {
            ctx.grants =
                ctx.resolve_call_grants(&policies.resolve(tool).grants, &tool.descriptor().name);
            let result = tool
                .execute(json!({"path": path, "pattern": pattern}), &ctx)
                .await;
            if allowed {
                assert_eq!(result.unwrap(), "\"file.txt\"");
            } else {
                assert!(
                    matches!(result, Err(crate::tool::ToolError::Execution(message))
                    if message == "Filesystem search is outside the allowed read paths")
                );
            }
        }
    }

    #[tokio::test]
    async fn fs_search_preserves_legacy_only_read_restrictions() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let work = root.join("work");
        fs::create_dir(&work).unwrap();
        let inside = work.join("file.txt");
        let outside = root.join("other.txt");
        fs::write(&inside, "needle\n").unwrap();
        fs::write(&outside, "needle\n").unwrap();
        let policies = |read| {
            let sec: SecurityConfig = serde_yaml::from_str(&format!(
                "tool_policies:\n  read_file:\n    grants:\n      fs:\n        allow_read: {read}\n"
            ))
            .unwrap();
            ToolPolicyRegistry::new(merge_legacy_security(
                sec.tool_policies.clone().unwrap(),
                &sec,
            ))
        };
        let agent = |read| {
            let config: AgentConfig = serde_yaml::from_str(&format!(
                "name: legacy\ngrants:\n  read_file:\n    fs:\n      allow_read: {read}\n"
            ))
            .unwrap();
            config.grants.unwrap()
        };
        let root_read = json!([work]).to_string();
        let (_, session) = fresh_session().await;
        let mut ctx = tool_context(session, Arc::new(ToolRegistry::new()));
        for (policy, per_tool, session, accepted) in [
            (Some(root_read.as_str()), None, "{}", true),
            (None, Some(root_read.as_str()), "{}", true),
            (Some("[]"), None, "{}", false),
            (None, Some("[]"), "{}", false),
            (Some("['.']"), Some(root_read.as_str()), "{}", false),
            (
                Some(root_read.as_str()),
                None,
                "fs: { allow_read: ['.'] }",
                false,
            ),
        ] {
            let policy = policy.map_or_else(ToolPolicyRegistry::empty, policies);
            ctx.agent_grants = per_tool.map(agent).unwrap_or_default();
            ctx.session_capabilities = serde_yaml::from_str(session).unwrap();
            for (tool, pattern) in [(&Glob as &dyn Tool, "*.txt"), (&Grep, "needle")] {
                ctx.grants =
                    ctx.resolve_call_grants(&policy.resolve(tool).grants, &tool.descriptor().name);
                for (path, allowed) in [(&inside, accepted), (&outside, false)] {
                    let result = tool
                        .execute(json!({"path": path, "pattern": pattern}), &ctx)
                        .await;
                    if allowed {
                        assert!(result.unwrap().starts_with("\"file.txt\""));
                    } else {
                        assert!(
                            matches!(result, Err(crate::tool::ToolError::Execution(message))
                            if message == "Filesystem search is outside the allowed read paths")
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn fs_search_respects_grants_ignores_and_binary_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let work = root.join("work");
        let outside = root.join("work-other");
        for dir in [
            work.join("nested"),
            work.join("excluded"),
            work.join("linked-ignore"),
            outside.clone(),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        // A search must not consult this rule above its allowed read root.
        fs::write(root.join(".gitignore"), "work/\n").unwrap();
        fs::write(
            work.join(".gitignore"),
            "*.tmp\nexcluded/\nnested/parent-rule.txt\n",
        )
        .unwrap();
        fs::write(
            work.join("nested/.gitignore"),
            "!keep.tmp\nlocal-rule.txt\n",
        )
        .unwrap();
        fs::write(outside.join(".gitignore"), "*.txt\n").unwrap();
        symlink(
            outside.join(".gitignore"),
            work.join("linked-ignore/.gitignore"),
        )
        .unwrap();
        for name in [
            "z.txt",
            "a.txt",
            "skip.tmp",
            "excluded/hidden.txt",
            "nested/keep.tmp",
            "nested/parent-rule.txt",
            "nested/local-rule.txt",
            "linked-ignore/visible.txt",
        ] {
            fs::write(work.join(name), "before\nA.b\naXb\nafter\n").unwrap();
        }
        fs::write(work.join("binary.txt"), b"A.b\n\0").unwrap();
        fs::write(work.join("not-utf8.txt"), b"A.b\n\xff").unwrap();
        fs::write(outside.join("private.txt"), "A.b\n").unwrap();
        symlink(&outside, work.join("alias")).unwrap();
        symlink(outside.join("private.txt"), work.join("alias.txt")).unwrap();
        let (_, session) = fresh_session().await;
        let mut ctx = tool_context(session, Arc::new(ToolRegistry::new()));
        ctx.grants.fs = Some(FsGrant {
            allow_read: Allowlist::Only(vec![work.to_str().unwrap().into()]),
            allow_write: Allowlist::Only(vec![]),
        });
        ctx.grants.shell = Some(ShellGrant {
            allow: Allowlist::Only(vec![]),
            ..Default::default()
        });
        let tools = FsInstance {
            manifest: FsExtension.manifest(),
        }
        .tools();
        let find = |name| {
            tools
                .iter()
                .find(|tool| tool.descriptor().name == name)
                .unwrap()
        };
        let glob = find("glob");
        let grep = find("grep");
        let args = json!({"path": work, "pattern": "**/*.{txt,tmp}", "max_results": 2});
        assert_eq!(
            glob.execute(args.clone(), &ctx).await.unwrap(),
            "\"a.txt\"\n\"binary.txt\"\n[page limit reached; continue with offset=3]"
        );
        let mut page = args;
        page["offset"] = json!(3);
        page["max_results"] = json!(100);
        assert_eq!(
            glob.execute(page, &ctx).await.unwrap(),
            "\"linked-ignore/visible.txt\"\n\"nested/keep.tmp\"\n\"not-utf8.txt\"\n\"z.txt\""
        );
        let matches = grep.execute(json!({"path": work, "pattern": "a.b", "literal": true, "ignore_case": true, "glob": "*.txt", "context": 1}), &ctx).await.unwrap();
        assert_eq!(
            matches,
            "\"a.txt\":2\n1-before\n2:A.b\n3-aXb\n\"z.txt\":2\n1-before\n2:A.b\n3-aXb"
        );
        assert_eq!(
            grep.execute(
                json!({"path": work.join("a.txt"), "pattern": "^a.b$"}),
                &ctx
            )
            .await
            .unwrap(),
            "\"a.txt\":3\n3:aXb"
        );
        assert_eq!(
            glob.execute(
                json!({"path": work.join("nested"), "pattern": "*.txt"}),
                &ctx
            )
            .await
            .unwrap(),
            "[no results]"
        );
        for path in [
            outside,
            work.join("../work-other"),
            work.join("alias"),
            work.join("alias/private.txt"),
            work.join("alias.txt"),
        ] {
            assert!(
                grep.execute(json!({"path": path, "pattern": "A.b"}), &ctx)
                    .await
                    .is_err(),
                "{}",
                path.display()
            );
        }
        ctx.grants.fs.as_mut().unwrap().allow_read = Allowlist::Only(vec![]);
        assert!(
            Glob.execute(json!({"path": work, "pattern": "**"}), &ctx)
                .await
                .is_err()
        );
    }
}
