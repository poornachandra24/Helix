//! Skills: instructions in `.md` and `.txt` files that the model can load when it needs them.

use anyhow::Result;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

pub struct SkillRegistry {
    skills_dir: PathBuf,
}

impl SkillRegistry {
    pub fn new(skills_dir: PathBuf) -> Result<Self> {
        if fs::create_dir_all(&skills_dir).is_ok() {
            return Ok(Self { skills_dir });
        }
        let fallback = std::env::temp_dir().join("helix_skills");
        fs::create_dir_all(&fallback)?;
        Ok(Self {
            skills_dir: fallback,
        })
    }

    /// The text of every skill by name, which is the file name without its ending.
    pub fn load(&self) -> HashMap<String, String> {
        let Ok(entries) = fs::read_dir(&self.skills_dir) else {
            return HashMap::new();
        };
        entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                let ending = path.extension().and_then(|e| e.to_str());
                path.is_file() && matches!(ending, Some("txt" | "md"))
            })
            .filter_map(|path| {
                let name = path.file_stem()?.to_str()?.to_string();
                Some((name, fs::read_to_string(&path).ok()?))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_text_files_are_skills() {
        let dir = tempfile::tempdir().unwrap();
        let skills = SkillRegistry::new(dir.path().join("new/skills")).unwrap();
        assert!(skills.load().is_empty());
        for name in ["release.md", "review.txt", "image.png", "README"] {
            fs::write(dir.path().join("new/skills").join(name), name).unwrap();
        }
        let found = skills.load();
        assert_eq!(found.len(), 2);
        assert_eq!(found["release"], "release.md");
        assert_eq!(found["review"], "review.txt");
    }
}
