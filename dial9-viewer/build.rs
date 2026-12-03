use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// Generates files in OUT_DIR for the new Agent Skills directory structure:
///
/// `skills.rs` — Constants for all skills:
///   - `SKILL_DIRS: &[SkillDir]` with name, description, skill_md content, and file lists
///   - `HEADER: &str` auto-generated overview from skill frontmatter
///   - `TOOLKIT_FILES: &[(&str, &str)]` for the `agents toolkit` command
fn main() {
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());

    println!("cargo::rerun-if-changed=skills");
    println!("cargo::rerun-if-changed=ui");

    let skills_dir = manifest_dir.join("skills");
    let mut skills: Vec<SkillInfo> = Vec::new();

    // Walk each subdirectory in skills/
    if skills_dir.is_dir() {
        let mut entries: Vec<_> = fs::read_dir(&skills_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir())
            .collect();
        entries.sort_by_key(|e| e.file_name());

        for entry in entries {
            let dir_path = entry.path();
            let skill_md_path = dir_path.join("SKILL.md");
            if !skill_md_path.exists() {
                continue;
            }
            let skill_md = fs::read_to_string(&skill_md_path).unwrap();
            let (name, description) = parse_frontmatter(&skill_md);
            if name.is_empty() || description.is_empty() {
                panic!(
                    "SKILL.md in {:?} has invalid frontmatter: name and description are required",
                    dir_path
                );
            }
            let body = strip_frontmatter(&skill_md);

            // Collect all files in the skill directory (recursively)
            let mut files: Vec<(String, PathBuf)> = Vec::new(); // (relative_path, src_rel)
            let base_relative_to_manifest_dir = Path::new("skills").join(entry.file_name());
            collect_files(
                &manifest_dir,
                &base_relative_to_manifest_dir,
                Path::new(""),
                &mut files,
            );

            skills.push(SkillInfo {
                name,
                description,
                body,
                files,
            });
        }
    }

    // Generate the header from skill descriptions
    let header = generate_header(&skills);
    let header_path = out_dir.join("header.md");
    fs::write(&header_path, &header).unwrap();

    // Generate skills.rs
    let dest = out_dir.join("skills.rs");
    let mut code = String::new();

    // HEADER constant
    code.push_str(&format!(
        "pub const HEADER: &str = {};\n\n",
        env_dir_include_str("OUT_DIR", "header.md")
    ));
    code.push_str(&format!(
        "pub const HEADER_BIN_PLACEHOLDER: &str = {HEADER_BIN_PLACEHOLDER:?};\n\n"
    ));

    // Write stripped body files to OUT_DIR for the `skill` command
    for skill in &skills {
        let body_path = out_dir.join(format!("{}-body.md", skill.name));
        fs::write(&body_path, &skill.body).unwrap();
    }

    // SKILL_DIRS array
    code.push_str("pub struct SkillDir {\n");
    code.push_str("    pub name: &'static str,\n");
    code.push_str("    pub description: &'static str,\n");
    code.push_str("    pub body: &'static str,\n");
    code.push_str("    pub files: &'static [(&'static str, &'static str)],\n");
    code.push_str("}\n\n");
    code.push_str("pub const SKILL_DIRS: &[SkillDir] = &[\n");
    for skill in &skills {
        code.push_str("    SkillDir {\n");
        code.push_str(&format!("        name: {:?},\n", skill.name));
        code.push_str(&format!("        description: {:?},\n", skill.description));
        code.push_str(&format!(
            "        body: {},\n",
            env_dir_include_str("OUT_DIR", format!("{}-body.md", skill.name))
        ));
        code.push_str("        files: &[\n");
        for (rel, src_rel) in &skill.files {
            code.push_str(&format!(
                "            ({:?}, {}),\n",
                rel,
                env_dir_include_str("CARGO_MANIFEST_DIR", src_rel)
            ));
        }
        code.push_str("        ],\n");
        code.push_str("    },\n");
    }
    code.push_str("];\n\n");

    // TOOLKIT_FILES: the scripts of the toolkit skill, identified by content
    // (it is the skill shipping the shared trace parser) so a directory rename
    // cannot silently empty the `agents toolkit` extraction.
    let toolkit_skill = skills
        .iter()
        .find(|s| {
            s.files
                .iter()
                .any(|(rel, _)| rel == "scripts/trace_parser.js")
        })
        .expect("no skill under skills/ ships scripts/trace_parser.js");
    code.push_str("pub const TOOLKIT_FILES: &[(&str, &str)] = &[\n");
    for (rel, src_rel) in &toolkit_skill.files {
        if let Some(filename) = rel.strip_prefix("scripts/") {
            code.push_str(&format!(
                "    ({:?}, {}),\n",
                filename,
                env_dir_include_str("CARGO_MANIFEST_DIR", src_rel)
            ));
        }
    }
    code.push_str("];\n");

    fs::write(dest, code).unwrap();
}

struct SkillInfo {
    name: String,
    description: String,
    body: String,
    files: Vec<(String, PathBuf)>, // (relative_path, rel_src)
}

fn env_dir_include_str(env: &str, path: impl AsRef<Path>) -> String {
    // Emit forward slashes: `include_str!` accepts them on all platforms, and a
    // backslash path (Windows) would be invalid escapes in the generated string.
    let path = path.as_ref().to_str().unwrap().replace('\\', "/");
    format!("include_str!(concat!(env!(\"{env}\"), \"/{path}\"))")
}

/// Recursively collect all files in a directory, resolving symlinks.
fn collect_files(
    manifest_dir: &Path,
    base: &Path,
    nested_dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) {
    let abs_dir = manifest_dir.join(base).join(nested_dir);
    let mut entries: Vec<_> = fs::read_dir(abs_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let abs_path = entry.path();
        let rel = nested_dir.join(entry.file_name());

        if abs_path.is_dir() && !abs_path.is_symlink() {
            collect_files(manifest_dir, base, &rel, out);
        } else if abs_path.is_file() || abs_path.is_symlink() {
            // Forward slashes: this string is both the archive key and what
            // `TOOLKIT_FILES` prefix-matches on, so it must not vary by host OS.
            let key = rel.to_string_lossy().replace('\\', "/");
            out.push((key, base.join(rel)));
        }
    }
}

/// Parse YAML frontmatter to extract name and description.
fn parse_frontmatter(content: &str) -> (String, String) {
    let mut name = String::new();
    let mut description = String::new();

    let skip = if content.starts_with("---\r\n") {
        5
    } else if content.starts_with("---\n") {
        4
    } else {
        return (name, description);
    };

    let rest = &content[skip..];
    if let Some(end) = rest.find("\n---") {
        let frontmatter = &rest[..end];
        for line in frontmatter.lines() {
            if let Some(val) = line.strip_prefix("name:") {
                name = val.trim().to_string();
            } else if let Some(val) = line.strip_prefix("description:") {
                description = val.trim().to_string();
            }
        }
    }
    (name, description)
}

/// Strip YAML frontmatter, returning just the markdown body.
fn strip_frontmatter(content: &str) -> String {
    let skip = if content.starts_with("---\r\n") {
        5
    } else if content.starts_with("---\n") {
        4
    } else {
        return content.to_string();
    };

    let rest = &content[skip..];
    if let Some(end) = rest.find("\n---") {
        let after = &rest[end + 4..]; // skip "\n---"
        // Skip the newline after closing ---
        after
            .strip_prefix("\r\n")
            .or_else(|| after.strip_prefix('\n'))
            .unwrap_or(after)
            .to_string()
    } else {
        content.to_string()
    }
}

/// Stands for the binary name in the generated header. The CLI replaces it with
/// the name it was run as, because the `dial9` and `dial9-viewer` binaries
/// share it and a reader may have only one of them.
const HEADER_BIN_PLACEHOLDER: &str = "{bin}";

/// Generate the overview header from skill metadata.
fn generate_header(skills: &[SkillInfo]) -> String {
    let mut out = String::from("# dial9 Trace Analysis Skills\n\n");
    out.push_str("dial9 traces capture the internal behavior of a Tokio async runtime: task polling, worker thread activity, queue depths, CPU profiling samples, scheduling delays, and task lifecycle events.\n\n");
    out.push_str("## Quick start\n\n");
    out.push_str("```bash\n");
    out.push_str("# Extract the JS analysis toolkit\n");
    out.push_str(&format!(
        "{HEADER_BIN_PLACEHOLDER} agents toolkit /tmp/d9-toolkit\n"
    ));
    out.push_str("node /tmp/d9-toolkit/analyze.js <trace.bin or directory>\n\n");
    out.push_str("# Unpack all skills as an Agent Skills directory\n");
    out.push_str(&format!(
        "{HEADER_BIN_PLACEHOLDER} agents skills /tmp/d9-skills\n"
    ));
    out.push_str("```\n\n");
    out.push_str("## Available skills\n\n");
    out.push_str("| Skill | Description |\n");
    out.push_str("|-------|-------------|\n");
    for skill in skills {
        let desc = if skill.description.len() > 120 {
            let boundary = skill
                .description
                .char_indices()
                .take_while(|(i, _)| *i < 117)
                .last()
                .map(|(i, c)| i + c.len_utf8())
                .unwrap_or(117);
            format!("{}...", &skill.description[..boundary])
        } else {
            skill.description.clone()
        };
        out.push_str(&format!("| `{}` | {} |\n", skill.name, desc));
    }
    out.push_str("\n## CLI commands\n\n");
    out.push_str("| Command | Description |\n");
    out.push_str("|---------|-------------|\n");
    out.push_str("| `agents` | Print this overview |\n");
    out.push_str("| `agents skill <name>` | Print a specific skill's instructions |\n");
    out.push_str("| `agents toolkit <dir>` | Extract JS analysis scripts to a directory |\n");
    out.push_str("| `agents skills <dir>` | Unpack all skills (Agent Skills spec layout) |\n");
    out
}
