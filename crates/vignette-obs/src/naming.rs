//! The names of the OBS resources a show manages: `vignette/<show>` and everything under it.

const PREFIX: &str = "vignette";
const SEPARATOR: char = '/';

/// The show's registry scene, `vignette/<show>`. Every managed input is created in it, disabled,
/// so an input outlives the scene items that place it.
pub fn registry_scene_name(show: &str) -> String {
    format!("{PREFIX}{SEPARATOR}{show}")
}

/// The OBS scene of a show scene, `vignette/<show>/<scene>`.
pub fn managed_scene_name(show: &str, scene: &str) -> String {
    format!("{PREFIX}{SEPARATOR}{show}{SEPARATOR}{scene}")
}

/// The OBS input of a show source, `vignette/<show>/<source>`.
pub fn managed_source_name(show: &str, source: &str) -> String {
    format!("{PREFIX}{SEPARATOR}{show}{SEPARATOR}{source}")
}

/// The OBS filter of a channel's filter, `vignette/<show>/<filter>`.
pub fn managed_filter_name(show: &str, filter: &str) -> String {
    format!("{PREFIX}{SEPARATOR}{show}{SEPARATOR}{filter}")
}

/// A name in a show's namespace: the registry scene (`id` none), or a scene or input ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedName {
    /// The scene or source ID; `None` for the registry scene.
    pub id: Option<String>,
}

/// Reads a name in `show`'s namespace. Anything else, including another show's resources and
/// operator-made ones, is `None`: never managed.
pub fn parse_managed_name(name: &str, show: &str) -> Option<ManagedName> {
    let parts: Vec<&str> = name.split(SEPARATOR).collect();
    if parts.first() != Some(&PREFIX) || parts.get(1) != Some(&show) {
        return None;
    }
    match parts.len() {
        2 => Some(ManagedName { id: None }),
        3 if is_stable_id(parts[2]) => Some(ManagedName { id: Some(parts[2].to_owned()) }),
        _ => None,
    }
}

/// The show whose namespace a name is in: `<show>` of `vignette/<show>` or `vignette/<show>/<id>`.
/// `None` for anything else, operator-made names included.
pub fn managed_show_of(name: &str) -> Option<&str> {
    let parts: Vec<&str> = name.split(SEPARATOR).collect();
    let (Some(&PREFIX), Some(&show)) = (parts.first(), parts.get(1)) else { return None };
    if !is_stable_id(show) {
        return None;
    }
    match parts.len() {
        2 => Some(show),
        3 if is_stable_id(parts[2]) => Some(show),
        _ => None,
    }
}

/// A stable ID, as `core/ids.ts` defines it: an alphanumeric first character, then letters,
/// numbers, `.`, `_` or `-`.
pub fn is_stable_id(id: &str) -> bool {
    let mut characters = id.chars();
    let Some(first) = characters.next() else { return false };
    first.is_ascii_alphanumeric()
        && characters.all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_the_shows_namespace() {
        assert_eq!(parse_managed_name("vignette/show", "show"), Some(ManagedName { id: None }));
        assert_eq!(
            parse_managed_name("vignette/show/main.bg", "show"),
            Some(ManagedName { id: Some("main.bg".into()) })
        );
        assert_eq!(parse_managed_name("vignette/other/main", "show"), None);
        assert_eq!(parse_managed_name("operator/desk", "show"), None);
        assert_eq!(parse_managed_name("vignette/show/a/b", "show"), None);
    }

    #[test]
    fn reads_the_show_of_a_managed_name() {
        assert_eq!(managed_show_of("vignette/show"), Some("show"));
        assert_eq!(managed_show_of("vignette/show/main"), Some("show"));
        assert_eq!(managed_show_of("vignette/show/a/b"), None);
        assert_eq!(managed_show_of("vignette"), None);
        assert_eq!(managed_show_of("Operator's scene"), None);
    }
}
