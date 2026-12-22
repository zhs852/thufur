//! Automatic setup: the answer file a new Windows machine gives Windows
//! Setup, which creates a local account and leaves out the network and
//! Microsoft account pages, so a guest without a network driver finishes
//! setup. Setup finds it at the root of removable media and caches it; at the
//! first sign-in the guest ejects the medium, which tells the manager to
//! delete it, since it holds the password, and to put the Thufur Tools image
//! in the optical drive, whose installer the same sign-in then starts.
use crate::config::{Architecture, Config, Guest};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path};

/// The answer medium's storage entry.
pub const ENTRY: &str = "Removable/Setup.img";
/// The volume label of the answer medium, which the first sign-in ejects.
pub const LABEL: &str = "THUFUR";
/// The name Setup looks for at the root of removable media.
const ANSWER: &str = "Autounattend.xml";
/// The Thufur Tools image's volume label, as `script/build-tools-image`
/// names it.
const TOOLS_LABEL: &str = "Thufur Tools";
/// How long the first sign-in waits for the Thufur Tools image.
const TOOLS_WAIT_SECONDS: u32 = 30;

/// The longest password Windows takes for a local account.
pub const PASSWORD_LIMIT: usize = 127;

/// Whether Windows takes `name` for a new local account: 1–20 characters,
/// not only dots and spaces, none Windows forbids, and not a built-in
/// account's.
pub fn valid_account(name: &str) -> bool {
    (1..=20).contains(&name.chars().count())
        && !name.chars().all(|c| c == '.' || c == ' ')
        && !name
            .chars()
            .any(|c| c.is_control() || "\"/\\[]:;|=,+*?<>@".contains(c))
        && ![
            "administrator",
            "guest",
            "defaultaccount",
            "wdagutilityaccount",
        ]
        .contains(&name.to_lowercase().as_str())
}

pub fn valid_password(password: &str) -> bool {
    password.chars().count() <= PASSWORD_LIMIT && !password.chars().any(char::is_control)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Setup {
    pub account: String,
    /// Left out of what the manager logs.
    #[serde(default, skip_serializing)]
    pub password: String,
}

impl Setup {
    /// Accepts a Windows machine and an account Windows can create.
    pub fn validate(&self, config: &Config) -> Result<(), String> {
        if config.guest.kind != Guest::Windows {
            return Err("Automatic setup is for Windows.".into());
        }
        if !valid_account(&self.account) {
            return Err("Use an account name of 1–20 characters without \" / \\ [ ] : ; | = , + * ? < > @, other than a built-in account’s.".into());
        }
        if !valid_password(&self.password) {
            return Err("Use a password of up to 127 characters.".into());
        }
        Ok(())
    }

    /// The answer file for a machine of `architecture`, whose first
    /// sign-in starts the Thufur Tools installer when `tools`.
    pub fn answer(&self, architecture: Architecture, tools: bool) -> String {
        let architecture = match architecture {
            Architecture::Aarch64 => "arm64",
            Architecture::X86_64 => "amd64",
            Architecture::X86 => "x86",
        };
        let component = |name: &str| {
            format!(
                r#"<component name="{name}" processorArchitecture="{architecture}" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS">"#
            )
        };
        let (account, password) = (escape(&self.account), escape(&self.password));
        // Setup takes a file from removable media only in windowsPE, and
        // only one with settings for that pass, which it then caches for the
        // later passes; the default UseConfigurationSet leaves Setup's pages
        // as they were. BypassNRO lets OOBE go on without a network where a
        // build still reads it; the local account and the hidden online pages
        // do the rest.
        let bypass = r"reg add HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\OOBE /v BypassNRO /t REG_DWORD /d 1 /f";
        let eject = format!(
            "powershell -NoProfile -Command \"$d = [IO.DriveInfo]::GetDrives() | Where-Object {{ $_.IsReady -and $_.VolumeLabel -eq '{LABEL}' }} | Select-Object -First 1; if ($d) {{ (New-Object -ComObject Shell.Application).Namespace(17).ParseName($d.Name.TrimEnd('\\')).InvokeVerb('Eject'); Start-Sleep 3 }}\""
        );
        // The manager puts the Thufur Tools image in the optical drive once the
        // eject arrives; its installer asks the user before it does anything.
        let install = format!(
            "powershell -NoProfile -Command \"$t = (Get-Date).AddSeconds({TOOLS_WAIT_SECONDS}); do {{ $d = [IO.DriveInfo]::GetDrives() | Where-Object {{ $_.DriveType -eq 'CDRom' -and $_.IsReady -and $_.VolumeLabel -eq '{TOOLS_LABEL}' }} | Select-Object -First 1; if (-not $d) {{ Start-Sleep 1 }} }} until ($d -or (Get-Date) -gt $t); if ($d) {{ Start-Process (Join-Path $d.Name 'setup.exe') }}\""
        );
        let install = match tools {
            true => format!(
                "\n        <SynchronousCommand wcm:action=\"add\"><Order>2</Order><CommandLine>{}</CommandLine></SynchronousCommand>",
                escape(&install)
            ),
            false => String::new(),
        };
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<unattend xmlns="urn:schemas-microsoft-com:unattend" xmlns:wcm="http://schemas.microsoft.com/WMIConfig/2002/State">
  <settings pass="windowsPE">
    {setup}
      <UseConfigurationSet>false</UseConfigurationSet>
    </component>
  </settings>
  <settings pass="specialize">
    {deployment}
      <RunSynchronous>
        <RunSynchronousCommand wcm:action="add"><Order>1</Order><Path>{bypass}</Path></RunSynchronousCommand>
      </RunSynchronous>
    </component>
  </settings>
  <settings pass="oobeSystem">
    {shell}
      <OOBE>
        <HideOnlineAccountScreens>true</HideOnlineAccountScreens>
        <HideLocalAccountScreen>true</HideLocalAccountScreen>
        <HideWirelessSetupInOOBE>true</HideWirelessSetupInOOBE>
      </OOBE>
      <UserAccounts>
        <LocalAccounts>
          <LocalAccount wcm:action="add">
            <Name>{account}</Name>
            <Group>Administrators</Group>
            <Password><Value>{password}</Value><PlainText>true</PlainText></Password>
          </LocalAccount>
        </LocalAccounts>
      </UserAccounts>
      <FirstLogonCommands>
        <SynchronousCommand wcm:action="add"><Order>1</Order><CommandLine>{eject}</CommandLine></SynchronousCommand>{install}
      </FirstLogonCommands>
    </component>
  </settings>
</unattend>
"#,
            setup = component("Microsoft-Windows-Setup"),
            deployment = component("Microsoft-Windows-Deployment"),
            shell = component("Microsoft-Windows-Shell-Setup"),
            eject = escape(&eject),
        )
    }
}

fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            c => escaped.push(c),
        }
    }
    escaped
}

/// Writes the answer medium for `setup` on a machine of `architecture` to
/// `path`, starting the Thufur Tools installer when `tools`.
pub fn write(
    setup: &Setup,
    architecture: Architecture,
    tools: bool,
    path: &Path,
) -> Result<(), String> {
    let answer = setup.answer(architecture, tools);
    fs::write(path, fat(ANSWER, answer.as_bytes())).map_err(|e| e.to_string())
}

const SECTOR: usize = 512;
/// The image: an MBR and one FAT12 partition of one-sector clusters
/// filling the rest of 1 MiB.
const SECTORS: usize = 2048;
const FAT_SECTORS: usize = 6;
const ROOT_ENTRIES: usize = 16;

/// A disk image whose one FAT12 volume, labelled [`LABEL`], holds `data` as
/// the file `name`, under a long name with its 8.3 alias.
fn fat(name: &str, data: &[u8]) -> Vec<u8> {
    let mut image = vec![0u8; SECTORS * SECTOR];
    let sectors = SECTORS - 1;
    // The MBR's first partition: FAT12 from the second sector.
    let entry = &mut image[446..462];
    entry[4] = 0x01;
    entry[8..12].copy_from_slice(&1u32.to_le_bytes());
    entry[12..16].copy_from_slice(&(sectors as u32).to_le_bytes());
    image[510..512].copy_from_slice(&[0x55, 0xaa]);

    let volume = &mut image[SECTOR..];
    let boot = &mut volume[..SECTOR];
    boot[..3].copy_from_slice(&[0xeb, 0x3c, 0x90]);
    boot[3..11].copy_from_slice(b"THUFUR  ");
    boot[11..13].copy_from_slice(&(SECTOR as u16).to_le_bytes());
    boot[13] = 1;
    boot[14..16].copy_from_slice(&1u16.to_le_bytes());
    boot[16] = 2;
    boot[17..19].copy_from_slice(&(ROOT_ENTRIES as u16).to_le_bytes());
    boot[19..21].copy_from_slice(&(sectors as u16).to_le_bytes());
    boot[21] = 0xf8;
    boot[22..24].copy_from_slice(&(FAT_SECTORS as u16).to_le_bytes());
    boot[24..26].copy_from_slice(&63u16.to_le_bytes());
    boot[26..28].copy_from_slice(&16u16.to_le_bytes());
    boot[28..32].copy_from_slice(&1u32.to_le_bytes());
    boot[36] = 0x80;
    boot[38] = 0x29;
    boot[39..43].copy_from_slice(&0x5448_5546u32.to_le_bytes());
    boot[43..54].copy_from_slice(&label());
    boot[54..62].copy_from_slice(b"FAT12   ");
    boot[510..512].copy_from_slice(&[0x55, 0xaa]);

    // The file takes the clusters from 2 on, chained in order.
    let clusters = data.len().div_ceil(SECTOR).max(1);
    let mut entries = vec![0xff8, 0xfff];
    entries.extend((3..clusters + 2).map(|next| next as u16));
    entries.push(0xfff);
    let mut table = vec![0u8; FAT_SECTORS * SECTOR];
    for (index, &value) in entries.iter().enumerate() {
        let at = index * 3 / 2;
        let pair = u16::from_le_bytes([table[at], table[at + 1]]);
        let pair = if index % 2 == 0 {
            pair & 0xf000 | value
        } else {
            pair & 0x000f | value << 4
        };
        table[at..at + 2].copy_from_slice(&pair.to_le_bytes());
    }
    for copy in 0..2 {
        let at = (1 + copy * FAT_SECTORS) * SECTOR;
        volume[at..at + table.len()].copy_from_slice(&table);
    }

    let root = (1 + 2 * FAT_SECTORS) * SECTOR;
    let short = *b"AUTOUN~1XML";
    let mut directory = Vec::new();
    let mut label_entry = [0u8; 32];
    label_entry[..11].copy_from_slice(&label());
    label_entry[11] = 0x08;
    directory.push(label_entry);
    directory.extend(long_name(name, &short));
    let mut file = [0u8; 32];
    file[..11].copy_from_slice(&short);
    file[11] = 0x20;
    file[26..28].copy_from_slice(&2u16.to_le_bytes());
    file[28..32].copy_from_slice(&(data.len() as u32).to_le_bytes());
    directory.push(file);
    for (index, entry) in directory.iter().enumerate() {
        volume[root + index * 32..][..32].copy_from_slice(entry);
    }
    let start = root + ROOT_ENTRIES * 32;
    volume[start..start + data.len()].copy_from_slice(data);
    image
}

fn label() -> [u8; 11] {
    let mut label = [b' '; 11];
    label[..LABEL.len()].copy_from_slice(LABEL.as_bytes());
    label
}

/// The long-name entries for `name`, last part first, each carrying the
/// checksum of its 8.3 alias `short`.
fn long_name(name: &str, short: &[u8; 11]) -> Vec<[u8; 32]> {
    let checksum = short
        .iter()
        .fold(0u8, |sum, &byte| sum.rotate_right(1).wrapping_add(byte));
    let mut units: Vec<u16> = name.encode_utf16().collect();
    if !units.len().is_multiple_of(13) {
        units.push(0);
    }
    units.resize(units.len().div_ceil(13) * 13, 0xffff);
    let parts = units.len() / 13;
    (0..parts)
        .rev()
        .map(|part| {
            let mut entry = [0u8; 32];
            entry[0] = (part + 1) as u8 | if part + 1 == parts { 0x40 } else { 0 };
            entry[11] = 0x0f;
            entry[13] = checksum;
            let offsets = (1..11)
                .step_by(2)
                .chain((14..26).step_by(2))
                .chain((28..32).step_by(2));
            for (offset, unit) in offsets.zip(&units[part * 13..][..13]) {
                entry[offset..offset + 2].copy_from_slice(&unit.to_le_bytes());
            }
            entry
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first sign-in ejects the answer medium first and then, on a
    /// machine with Thufur Tools, starts the installer from the image the
    /// build labels so; without, it only ejects.
    #[test]
    fn first_sign_in_starts_tools_after_the_eject() {
        let setup = Setup {
            account: "User".into(),
            password: String::new(),
        };
        let commands = |tools| {
            let answer = setup.answer(Architecture::Aarch64, tools);
            let start = answer.find("<FirstLogonCommands>").unwrap();
            let end = answer.find("</FirstLogonCommands>").unwrap();
            answer[start..end]
                .split("<SynchronousCommand ")
                .skip(1)
                .map(|command| command.trim_end().to_owned())
                .collect::<Vec<_>>()
        };
        let with = commands(true);
        assert_eq!(with.len(), 2);
        assert!(
            with[0].contains("<Order>1</Order>")
                && with[0].contains(&format!("&apos;{LABEL}&apos;"))
        );
        assert!(with[1].contains("<Order>2</Order>") && with[1].contains("setup.exe"));
        assert!(with[1].contains(&format!("-eq &apos;{TOOLS_LABEL}&apos;")));
        assert_eq!(commands(false), with[..1]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "attaches a disk image with hdiutil in make check-manager"]
    fn answer_medium_mounts() {
        let directory = std::env::temp_dir().join(format!("thufur-setup-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let image = directory.join("Setup.img");
        let data: Vec<u8> = (0..1500u32).map(|i| (i % 251) as u8).collect();
        fs::write(&image, fat(ANSWER, &data)).unwrap();
        let mount = directory.join("mount");
        let status = std::process::Command::new("hdiutil")
            .args(["attach", "-quiet", "-readonly", "-nobrowse", "-mountpoint"])
            .arg(&mount)
            .args(["-imagekey", "diskimage-class=CRawDiskImage"])
            .arg(&image)
            .status()
            .unwrap();
        assert!(status.success());
        let read = fs::read(mount.join(ANSWER));
        let names: Vec<_> = fs::read_dir(&mount)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        let _ = std::process::Command::new("hdiutil")
            .args(["detach", "-quiet"])
            .arg(&mount)
            .status();
        let _ = fs::remove_dir_all(&directory);
        assert_eq!(names, [ANSWER]);
        assert_eq!(read.unwrap(), data);
    }
}
