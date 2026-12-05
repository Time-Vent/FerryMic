; FerryMic 的 Windows 安装包（Inno Setup 脚本）。
; Windows installer for FerryMic (Inno Setup script).
;
; 用法 Usage（PowerShell，已装 Inno Setup 7）：
;   & "C:\Program Files\Inno Setup 7\ISCC.exe" `
;       /DAppVersion=0.1.1 `
;       /DSourceExe=C:\path\to\FerryMic.exe `
;       /DRedistDir=C:\path\to\redist `
;       /O"C:\path\to\Releases" `
;       "installer\FerryMic.iss"
;
; 默认（不传定义时）：exe 取 ..\target\release\FerryMic.exe，安装包输出到 installer\output。
;
; 另外：redist\MicrosoftEdgeWebView2Setup.exe 是微软官方的 WebView2 引导程序（约 1.8 MB），
; 系统里没有 WebView2 运行库时用它来装。它是构建时下载的，不放进仓库；没有这份文件时安装包
; 会跳过这一步（此时要求目标机器已经装过 WebView2，Win10/11 一般都装过）。
; Also: redist\MicrosoftEdgeWebView2Setup.exe is Microsoft's WebView2 bootstrapper (~1.8 MB),
; used to install the runtime when it is missing. It is downloaded at build time and not kept
; in the repository; without it the installer simply skips that step.
;   Invoke-WebRequest "https://go.microsoft.com/fwlink/p/?LinkId=2124703" -OutFile "installer\redist\MicrosoftEdgeWebView2Setup.exe"

#define AppName "FerryMic"
#define AppExeName "FerryMic.exe"
#define AppPublisher "FerryMic"
#define AppUrl "https://github.com/soundbridge/soundbridge"
; AppId 一旦发布就不要改，Windows 靠它认定「同一个程序」以便升级。
; Never change the AppId after the first release: it is how Windows recognises an upgrade.
#define AppId "{{6B0F2D4E-9A3C-4F5B-8E7D-2C1A9B4E6F30}"

#ifndef AppVersion
  #define AppVersion "0.1.1"
#endif
#ifndef SourceExe
  #define SourceExe "..\target\release\FerryMic.exe"
#endif
#ifndef RedistDir
  #define RedistDir "redist"
#endif

[Setup]
AppId={#AppId}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppUrl}
AppSupportURL={#AppUrl}
AppUpdatesURL={#AppUrl}
VersionInfoVersion={#AppVersion}
; 固定装进当前用户的 Programs 目录（和「仅为我安装」一个效果），不问「所有用户」也不提权限。
; 一打开就停在「选择目标位置」这一步：没有欢迎页、没有语言选择页（语言在软件里选）。
; Always installs into the current user's Programs folder (what "just me" would do), no
; all-users question and no privilege prompt. The wizard opens straight on the destination
; page: no welcome page, no language page (the language is picked inside the app).
DefaultDirName={localappdata}\Programs\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
DisableWelcomePage=yes
; 升级时也照常显示「选择目标位置」这一步（默认 auto 会把它藏起来）。
; Show the destination page even on an upgrade (the default "auto" would hide it).
DisableDirPage=no
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputDir=output
OutputBaseFilename=FerryMic_{#AppVersion}_windows_x64_setup
SetupIconFile=..\apps\app\icons\icon.ico
UninstallDisplayIcon={app}\{#AppExeName}
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
; 语言选择页也不要。No language-selection page either.
ShowLanguageDialog=no

[Languages]
; 不弹语言选择页：安装程序自动用系统语言（中文系统中文、英文系统英文），软件语言在软件里选。
; No language page: the installer follows the system language on its own (Chinese/English);
; the app's language is picked inside the app.
Name: "chinesesimplified"; MessagesFile: "compiler:Languages\ChineseSimplified.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
; 就一个 exe：界面、服务、启动画面都编在里面。The app is a single exe: the UI, the service
; and the splash are all compiled in.
Source: "{#SourceExe}"; DestDir: "{app}"; Flags: ignoreversion
; WebView2 运行库：系统里没有时用这个引导程序静默安装（需要联网；没有这份文件就跳过）。
; The WebView2 runtime: this bootstrapper installs it silently when missing (needs a network
; connection; skipped when the file isn't there).
Source: "{#RedistDir}\MicrosoftEdgeWebView2Setup.exe"; DestDir: "{tmp}"; Flags: deleteafterinstall skipifsourcedoesntexist

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExeName}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; Tasks: desktopicon

[Run]
Filename: "{tmp}\MicrosoftEdgeWebView2Setup.exe"; Parameters: "/silent /install"; StatusMsg: "正在安装 WebView2 运行库… Installing the WebView2 runtime…"; Flags: waituntilterminated; Check: WebView2Missing
Filename: "{app}\{#AppExeName}"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
; 升级 / 卸载时不留下空目录。Don't leave an empty folder behind.
Type: dirifempty; Name: "{app}"

[Code]
const
  // WebView2（Evergreen）在注册表里的位置。Where the Evergreen WebView2 runtime registers.
  WebView2Key = 'SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';

/// 需要装 WebView2 吗：系统里没有，并且安装包里带着引导程序（没带就跳过，免得弹出错误框）。
/// Does WebView2 need installing: it is missing AND the bootstrapper was bundled (otherwise
/// skip, so no error box pops up).
function WebView2Missing: Boolean;
var
  Version: String;
begin
  Result := (
    not (
      RegQueryStringValue(HKCU, WebView2Key, 'pv', Version) or
      RegQueryStringValue(HKLM, WebView2Key, 'pv', Version) or
      RegQueryStringValue(HKLM32, WebView2Key, 'pv', Version)
    )
  ) and FileExists(ExpandConstant('{tmp}\MicrosoftEdgeWebView2Setup.exe'));
end;
