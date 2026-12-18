//! Windows taskbar jump list.
//!
//! Tasks: one "Launch KovaaK's" entry. Favorites: up to three pinned
//! benchmarks, each opening its detail page through `--open-benchmark <id>`.
//! COM errors are logged and ignored — a jump list is a convenience and must
//! never block startup or a favorite toggle.

use std::path::Path;

/// One favorites entry shown in the jump list's Favorites category.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JumpItem {
    pub benchmark_id: i64,
    pub title: String,
}

/// Cap favorites to three entries, preserving pin order.
pub fn favorite_jump_items(favorites: &[(i64, String)]) -> Vec<JumpItem> {
    favorites
        .iter()
        .take(3)
        .map(|(id, title)| JumpItem {
            benchmark_id: *id,
            title: title.clone(),
        })
        .collect()
}

/// Rebuild the taskbar jump list for this process. Best-effort: errors are
/// logged, never returned.
pub fn refresh(exe: &Path, favorites: &[JumpItem]) {
    #[cfg(windows)]
    if let Err(e) = write_jumplist(exe, favorites) {
        eprintln!("jump list update skipped: {e}");
    }
    #[cfg(not(windows))]
    {
        let _ = (exe, favorites);
    }
}

#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// System.Title (PKEY_Title): {F29F85E0-4FF9-1068-AB91-08002B27B3D9}, 2.
#[cfg(windows)]
fn pkey_title() -> windows::Win32::Foundation::PROPERTYKEY {
    use windows::core::GUID;
    windows::Win32::Foundation::PROPERTYKEY {
        fmtid: GUID::from_u128(0xf29f85e0_4ff9_1068_ab91_08002b27b3d9),
        pid: 2,
    }
}

#[cfg(windows)]
fn shell_link(
    exe: &[u16],
    args: &[u16],
    title: &str,
) -> windows::core::Result<windows::Win32::UI::Shell::IShellLinkW> {
    use windows::core::{Interface, PCWSTR};
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

    let link: IShellLinkW = unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)? };
    let description = wide(title);
    unsafe {
        link.SetPath(PCWSTR(exe.as_ptr()))?;
        link.SetArguments(PCWSTR(args.as_ptr()))?;
        link.SetIconLocation(PCWSTR(exe.as_ptr()), 0)?;
        link.SetDescription(PCWSTR(description.as_ptr()))?;
    }
    // The jump list display name comes from System.Title, not SetDescription.
    let store: IPropertyStore = link.cast()?;
    let value = PROPVARIANT::from(title);
    let key = pkey_title();
    unsafe {
        store.SetValue(&key, &value)?;
        store.Commit()?;
    }
    Ok(link)
}

#[cfg(windows)]
fn write_jumplist(exe: &Path, favorites: &[JumpItem]) -> windows::core::Result<()> {
    use windows::core::{Interface, PCWSTR};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::Common::{IObjectArray, IObjectCollection};
    use windows::Win32::UI::Shell::{
        DestinationList, EnumerableObjectCollection, ICustomDestinationList,
    };

    // Command handlers run on worker threads; COM must be initialized here.
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let initialized = hr.is_ok();
    let result = (|| -> windows::core::Result<()> {
        let exe_wide = wide(&exe.to_string_lossy());
        let dl: ICustomDestinationList =
            unsafe { CoCreateInstance(&DestinationList, None, CLSCTX_INPROC_SERVER)? };
        let mut slots = 0u32;
        let _removed: IObjectArray = unsafe { dl.BeginList(&mut slots)? };

        let tasks: IObjectCollection =
            unsafe { CoCreateInstance(&EnumerableObjectCollection, None, CLSCTX_INPROC_SERVER)? };
        let launch_args = wide("--launch-kovaaks");
        let task_link = shell_link(&exe_wide, &launch_args, "Launch KovaaK's")?;
        unsafe { tasks.AddObject(&task_link)? };
        let tasks_array: IObjectArray = tasks.cast()?;
        unsafe { dl.AddUserTasks(&tasks_array)? };

        if !favorites.is_empty() {
            let favorite_links: IObjectCollection = unsafe {
                CoCreateInstance(&EnumerableObjectCollection, None, CLSCTX_INPROC_SERVER)?
            };
            for item in favorites {
                let args = wide(&format!("--open-benchmark {}", item.benchmark_id));
                let link = shell_link(&exe_wide, &args, &item.title)?;
                unsafe { favorite_links.AddObject(&link)? };
            }
            let favorites_array: IObjectArray = favorite_links.cast()?;
            let category = wide("Favorites");
            // Some machines disable jump-list history in Privacy settings;
            // AppendCategory then returns E_ACCESSDENIED. Keep the tasks.
            if let Err(e) =
                unsafe { dl.AppendCategory(PCWSTR(category.as_ptr()), &favorites_array) }
            {
                eprintln!("jump list favorites skipped: {e}");
            }
        }

        unsafe { dl.CommitList()? };
        Ok(())
    })();
    if initialized {
        unsafe { CoUninitialize() };
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_favorites_at_three_in_pin_order() {
        let favorites = vec![
            (3, "Third".to_string()),
            (1, "First".to_string()),
            (2, "Second".to_string()),
            (4, "Fourth".to_string()),
        ];
        let items = favorite_jump_items(&favorites);
        assert_eq!(
            items,
            vec![
                JumpItem {
                    benchmark_id: 3,
                    title: "Third".to_string()
                },
                JumpItem {
                    benchmark_id: 1,
                    title: "First".to_string()
                },
                JumpItem {
                    benchmark_id: 2,
                    title: "Second".to_string()
                },
            ]
        );
    }

    #[test]
    fn empty_favorites_contribute_no_links() {
        assert!(favorite_jump_items(&[]).is_empty());
    }
}
