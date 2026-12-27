//! Verify the two-principal Windows DACL by binary SID identity.
//!
//! SDDL is a display format: Windows can render well-known accounts (including
//! the local Administrator) using aliases rather than the token's numeric SID.
//! A binary comparison avoids that ambiguity without trusting any extra SID.

const ACCESS_ALLOWED: u8 = 0;
const OBJECT_AND_CONTAINER_INHERIT: u8 = 0x03;

// Binary S-1-5-18 (LocalSystem): revision, subauthority count, identifier
// authority (big endian), and RID (little endian).
const SYSTEM_SID: &[u8] = &[1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0];

/// The supplied ACEs come from a structurally validated DACL. Their layout
/// is ACE_HEADER (4 bytes), ACCESS_MASK (4 bytes), then the trustee SID.
///
/// Require exactly the two ordinary allow ACEs; no other principals, deny,
/// object, callback or conditional ACEs. Compare whole binary SIDs rather
/// than just an authority, alias, account name or RID.
pub(super) fn private_dacl(aces: &[&[u8]], sid: &[u8], directory: bool) -> bool {
    if aces.len() != 2 {
        return false;
    }
    let mut user = false;
    let mut system = false;
    for ace in aces {
        let [kind, flags, low, high, ..] = **ace else {
            return false;
        };
        if kind != ACCESS_ALLOWED
            || usize::from(u16::from_le_bytes([low, high])) != ace.len()
            || (directory && flags & OBJECT_AND_CONTAINER_INHERIT != OBJECT_AND_CONTAINER_INHERIT)
        {
            return false;
        }
        let Some(trustee) = ace.get(8..) else {
            return false;
        };
        match trustee {
            SYSTEM_SID if !system => system = true,
            who if who == sid && who != SYSTEM_SID && !user => user = true,
            _ => return false,
        }
    }
    user && system
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(domain: u32, rid: u32) -> Vec<u8> {
        // S-1-5-21-<domain>-2-3-<rid>
        let mut sid = vec![1, 5, 0, 0, 0, 0, 0, 5];
        for component in [21, domain, 2, 3, rid] {
            sid.extend(component.to_le_bytes());
        }
        sid
    }

    fn ace(kind: u8, flags: u8, sid: &[u8]) -> Vec<u8> {
        let size = u16::try_from(sid.len() + 8).unwrap().to_le_bytes();
        let mut ace = vec![kind, flags, size[0], size[1]];
        ace.extend(0x001f_01ffu32.to_le_bytes()); // FILE_ALL_ACCESS
        ace.extend(sid);
        ace
    }

    #[test]
    fn only_exact_private_account_and_system_sids_are_admitted() {
        for rid in [500, 1001] {
            let user = account(1, rid);
            let u = ace(0, 3, &user);
            let s = ace(0, 3, SYSTEM_SID);
            assert!(private_dacl(&[&u, &s], &user, true));
            assert!(private_dacl(&[&s, &u], &user, true));
            // Same administrator RID in another domain is not this account.
            assert!(!private_dacl(&[&u, &s], &account(7, rid), true));
            assert!(!private_dacl(&[&u, &s], &account(1, 1002), true));
            assert!(!private_dacl(&[&u, &u], &user, true));
            assert!(!private_dacl(&[&s, &s], &user, true));
            // The Administrators group is not the individual Administrator.
            let admins = ace(0, 3, &[1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 32, 2, 0, 0]);
            assert!(!private_dacl(&[&admins, &s], &user, true));
            assert!(!private_dacl(&[&u, &s, &admins], &user, true));
        }
    }

    #[test]
    fn incomplete_unexpected_or_malformed_aces_fail_closed() {
        let user = account(1, 500);
        let u = ace(0, 3, &user);
        let s = ace(0, 3, SYSTEM_SID);
        assert!(!private_dacl(&[], &user, true));
        assert!(!private_dacl(&[&u], &user, true));
        for kind in [1, 5, 9] {
            // deny, object allow, callback allow
            let unexpected = ace(kind, 3, &user);
            assert!(!private_dacl(&[&unexpected, &s], &user, true));
        }
        let inherited_file = ace(0, 0x10, &user);
        assert!(!private_dacl(&[&inherited_file, &s], &user, true));
        assert!(private_dacl(&[&inherited_file, &s], &user, false));
        for end in 0..u.len() {
            assert!(!private_dacl(&[&u[..end], &s], &user, true));
        }
        let mut trailing = u.clone();
        trailing.push(0);
        assert!(!private_dacl(&[&trailing, &s], &user, true));
        let mut wrong_domain = u;
        wrong_domain[20] ^= 1;
        assert!(!private_dacl(&[&wrong_domain, &s], &user, true));
    }
}
