//! Fixed inherited-descriptor manifest used by the FreeBSD Capsicum launcher.

pub(crate) const EXTERNAL_FD_START: i32 = 5;
pub(crate) const MAX_EXTERNAL_ROOTS: usize = 32;
#[cfg(target_os = "freebsd")]
pub(crate) const EXTERNAL_FDS_ENV: &str = "NEURUST_EXTERNAL_WORKSPACE_FDS";
#[cfg(target_os = "freebsd")]
pub(crate) const EXTERNAL_FD_KINDS_ENV: &str = "NEURUST_EXTERNAL_WORKSPACE_FD_KINDS";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExternalDescriptorKind {
    File,
    Directory,
}

pub(crate) fn parse_external_descriptor_manifest(
    descriptors: Option<&str>,
    kinds: Option<&str>,
) -> Result<Vec<(i32, ExternalDescriptorKind)>, String> {
    let (Some(descriptors), Some(kinds)) = (descriptors, kinds) else {
        return if descriptors.is_none() && kinds.is_none() {
            Ok(Vec::new())
        } else {
            Err("Capsicum external descriptors and kinds must be supplied together".into())
        };
    };
    if descriptors.is_empty() || kinds.is_empty() {
        return Err("Capsicum external descriptor manifest is empty".into());
    }
    let descriptors = descriptors
        .split(',')
        .map(|value| {
            value
                .parse::<i32>()
                .map_err(|_| "Capsicum external descriptor number is invalid".to_owned())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let kinds = kinds
        .split(',')
        .map(|value| match value {
            "file" => Ok(ExternalDescriptorKind::File),
            "directory" => Ok(ExternalDescriptorKind::Directory),
            _ => Err("Capsicum external descriptor kind is invalid".to_owned()),
        })
        .collect::<Result<Vec<_>, _>>()?;
    if descriptors.len() > MAX_EXTERNAL_ROOTS || descriptors.len() != kinds.len() {
        return Err("Capsicum external descriptor manifest has an invalid size".into());
    }
    descriptors
        .into_iter()
        .zip(kinds)
        .enumerate()
        .map(|(index, (fd, kind))| {
            let expected = EXTERNAL_FD_START
                .checked_add(index as i32)
                .ok_or_else(|| "Capsicum external descriptor number overflowed".to_owned())?;
            if fd != expected {
                return Err("Capsicum external descriptors must use their assigned slots".into());
            }
            Ok((fd, kind))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        EXTERNAL_FD_START, ExternalDescriptorKind, MAX_EXTERNAL_ROOTS,
        parse_external_descriptor_manifest,
    };

    #[test]
    fn external_descriptor_manifest_matches_the_assigned_fd_slots() {
        assert!(parse_external_descriptor_manifest(None, None).unwrap().is_empty());
        assert_eq!(
            parse_external_descriptor_manifest(Some("5,6"), Some("directory,file"))
                .expect("ordered descriptor manifest"),
            vec![(5, ExternalDescriptorKind::Directory), (6, ExternalDescriptorKind::File)]
        );
        assert!(parse_external_descriptor_manifest(Some("6"), Some("file")).is_err());
        assert!(parse_external_descriptor_manifest(Some("5,6"), Some("file")).is_err());
        assert!(parse_external_descriptor_manifest(Some("5"), Some("socket")).is_err());
        assert!(parse_external_descriptor_manifest(Some(""), Some("")).is_err());
        assert!(parse_external_descriptor_manifest(Some("5"), None).is_err());

        let descriptors = (0..MAX_EXTERNAL_ROOTS)
            .map(|index| (EXTERNAL_FD_START + index as i32).to_string())
            .collect::<Vec<_>>()
            .join(",");
        let kinds = vec!["directory"; MAX_EXTERNAL_ROOTS].join(",");
        assert_eq!(
            parse_external_descriptor_manifest(Some(&descriptors), Some(&kinds)).unwrap().len(),
            MAX_EXTERNAL_ROOTS
        );
        let too_many_descriptors =
            format!("{descriptors},{}", EXTERNAL_FD_START + MAX_EXTERNAL_ROOTS as i32);
        let too_many_kinds = format!("{kinds},directory");
        assert!(
            parse_external_descriptor_manifest(Some(&too_many_descriptors), Some(&too_many_kinds))
                .is_err()
        );
    }
}
