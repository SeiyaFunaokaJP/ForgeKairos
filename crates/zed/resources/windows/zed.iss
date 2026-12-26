[Setup]
AppId={#AppId}
AppName={#AppName}
AppVerName={#AppDisplayName}
AppPublisher=ForgeKairos contributors
AppPublisherURL=https://github.com/SeiyaFunaokaJP/ForgeKairos
AppSupportURL=https://github.com/SeiyaFunaokaJP/ForgeKairos/issues
AppUpdatesURL=https://github.com/SeiyaFunaokaJP/ForgeKairos/releases
DefaultGroupName={#AppName}
; The Start menu folder of a build from before the rename is removed below
; (InstallDelete), so the shortcut goes into the folder of the current name.
UsePreviousGroup=no
DisableProgramGroupPage=yes
DisableReadyPage=yes
AllowNoIcons=yes
OutputDir={#OutputDir}
OutputBaseFilename={#AppSetupName}
Compression={#Compression}
SolidCompression=yes
UninstallLogMode=append
AppMutex={code:GetAppMutex}
SetupMutex={#AppMutex}Setup
; WizardImageFile="{#ResourcesDir}\inno-100.bmp,{#ResourcesDir}\inno-125.bmp,{#ResourcesDir}\inno-150.bmp,{#ResourcesDir}\inno-175.bmp,{#ResourcesDir}\inno-200.bmp,{#ResourcesDir}\inno-225.bmp,{#ResourcesDir}\inno-250.bmp"
; WizardSmallImageFile="{#ResourcesDir}\inno-small-100.bmp,{#ResourcesDir}\inno-small-125.bmp,{#ResourcesDir}\inno-small-150.bmp,{#ResourcesDir}\inno-small-175.bmp,{#ResourcesDir}\inno-small-200.bmp,{#ResourcesDir}\inno-small-225.bmp,{#ResourcesDir}\inno-small-250.bmp"
SetupIconFile={#ResourcesDir}\{#AppIconName}.ico
UninstallDisplayIcon={app}\{#AppExeName}.exe
ChangesEnvironment=true
ChangesAssociations=true
MinVersion=10.0.16299
SourceDir={#SourceDir}
AppVersion={#Version}
VersionInfoVersion={#Version}
ShowLanguageDialog=auto
WizardStyle=modern

CloseApplications=force

#if GetEnv("ZED_SIGN_BUNDLE") != ""
SignTool=Defaultsign
#endif

DefaultDirName={autopf}\{#AppName}
PrivilegesRequired=lowest

ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible

[Languages]
; Listed first so Japanese is preselected when Windows' UI language matches none of these.
; Upstream shows Zed's Terms of Service as a license to accept. This fork
; shows its own notice instead, as an information page: the GPL needs no acceptance
; to install or run the program. The RTF comes from script\generate-notice-rtf.py.
Name: "japanese"; MessagesFile: "{#ResourcesDir}\messages\Default.ja.isl,{#ResourcesDir}\messages\ja.isl"; InfoBeforeFile: "script\terms\notice.ja.rtf"
Name: "english"; MessagesFile: "compiler:Default.isl,{#ResourcesDir}\messages\en.isl"; InfoBeforeFile: "script\terms\notice.en.rtf"
Name: "simplifiedChinese"; MessagesFile: "{#ResourcesDir}\messages\Default.zh-cn.isl,{#ResourcesDir}\messages\zh-cn.isl"; InfoBeforeFile: "script\terms\notice.zh-cn.rtf"
; Inno Setup's own Traditional Chinese file is unofficial, so the fork ships one. Language
; detection never gives Simplified to Traditional Chinese Windows (zh-TW, zh-HK, zh-MO) or
; Traditional to Simplified (zh-CN, zh-SG), even by the primary language.
Name: "traditionalChinese"; MessagesFile: "{#ResourcesDir}\messages\Default.zh-tw.isl,{#ResourcesDir}\messages\zh-tw.isl"; InfoBeforeFile: "script\terms\notice.zh-tw.rtf"
; Inno Setup ships these message files itself. The notice has no translation in these
; languages yet, so they show the English one.
Name: "german"; MessagesFile: "compiler:Languages\German.isl,{#ResourcesDir}\messages\de.isl"; InfoBeforeFile: "script\terms\notice.en.rtf"
Name: "french"; MessagesFile: "compiler:Languages\French.isl,{#ResourcesDir}\messages\fr.isl"; InfoBeforeFile: "script\terms\notice.en.rtf"
Name: "spanish"; MessagesFile: "compiler:Languages\Spanish.isl,{#ResourcesDir}\messages\es.isl"; InfoBeforeFile: "script\terms\notice.en.rtf"
Name: "brazilianPortuguese"; MessagesFile: "compiler:Languages\BrazilianPortuguese.isl,{#ResourcesDir}\messages\pt-br.isl"; InfoBeforeFile: "script\terms\notice.en.rtf"
Name: "korean"; MessagesFile: "compiler:Languages\Korean.isl,{#ResourcesDir}\messages\ko.isl"; InfoBeforeFile: "script\terms\notice.en.rtf"

[UninstallDelete]
; Delete logs
Type: filesandordirs; Name: "{app}\tools"
Type: filesandordirs; Name: "{app}\updates"
; Delete newer files which may not have been added by the initial installation
Type: filesandordirs; Name: "{app}\x64"
Type: filesandordirs; Name: "{app}\arm64"


[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "addcontextmenufiles"; Description: "{cm:AddContextMenuFiles,{#AppDisplayName}}"; GroupDescription: "{cm:Other}"
Name: "addcontextmenufolders"; Description: "{cm:AddContextMenuFolders,{#AppDisplayName}}"; GroupDescription: "{cm:Other}"
Name: "associatewithfiles"; Description: "{cm:AssociateWithFiles,{#AppDisplayName}}"; GroupDescription: "{cm:Other}"
Name: "addtopath"; Description: "{cm:AddToPath}"; GroupDescription: "{cm:Other}"

[InstallDelete]
; What a build from before the rename installed under upstream's executable
; names. An update leaves these to auto_update_helper, which moves them out
; once the running build has exited.
Type: files; Name: "{app}\Zed.exe"; Check: not IsUpdating
Type: files; Name: "{app}\bin\zed.exe"; Check: not IsUpdating
Type: files; Name: "{app}\bin\zed"; Check: not IsUpdating
; The remote server archives that build shipped, for a fresh or repeated
; install. An update leaves them to auto_update_helper too, which removes
; them as it moves the archives under the new name into place.
Type: files; Name: "{app}\bin\zed-remote-server-*"; Check: not IsUpdating
#if LegacyAppName != ""
Type: filesandordirs; Name: "{userprograms}\{#LegacyAppName}"
Type: files; Name: "{autodesktop}\{#LegacyAppName}.lnk"
#endif

[Dirs]
Name: "{app}"; AfterInstall: DisableAppDirInheritance

[Files]
Source: "{#ResourcesDir}\{#AppExeName}.exe"; DestDir: "{code:GetInstallDir}"; Flags: ignoreversion
Source: "{#ResourcesDir}\bin\*"; DestDir: "{code:GetInstallDir}\bin"; Flags: ignoreversion
Source: "{#ResourcesDir}\tools\*"; DestDir: "{app}\tools"; Flags: ignoreversion
; Licenses of the third-party binaries shipped in bin\ (clang-format is Apache-2.0
; with LLVM Exceptions, whose section 4(a) requires the license to travel with it).
Source: "{#ResourcesDir}\licenses\*"; DestDir: "{app}\licenses"; Flags: ignoreversion
#ifdef WithExplorerExtension
; Inno calls install hooks once per matched file, so bracket the package files explicitly.
Source: "{#ResourcesDir}\appx\Zed.appx"; DestDir: "{app}\appx"; BeforeInstall: RemoveAppxPackage; Flags: ignoreversion; Check: IsWindows11OrLater
Source: "{#ResourcesDir}\appx\Logo.png"; DestDir: "{app}\appx"; Flags: ignoreversion; Check: IsWindows11OrLater
Source: "{#ResourcesDir}\appx\explorer_command.dll"; DestDir: "{app}\appx"; AfterInstall: AddAppxPackage; Flags: ignoreversion; Check: IsWindows11OrLater
#endif
#ifexist ResourcesDir + "\x64\OpenConsole.exe"
Source: "{#ResourcesDir}\x64\OpenConsole.exe"; DestDir: "{code:GetInstallDir}\x64"; Flags: ignoreversion
#endif
#ifexist ResourcesDir + "\arm64\OpenConsole.exe"
Source: "{#ResourcesDir}\arm64\OpenConsole.exe"; DestDir: "{code:GetInstallDir}\arm64"; Flags: ignoreversion
#endif
Source: "{#ResourcesDir}\conpty.dll"; DestDir: "{code:GetInstallDir}"; Flags: ignoreversion

[Icons]
Name: "{group}\{#AppName}"; Filename: "{app}\{#AppExeName}.exe"; AppUserModelID: "{#AppUserId}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}.exe"; Tasks: desktopicon; AppUserModelID: "{#AppUserId}"

[Run]
Filename: "{app}\{#AppExeName}.exe"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall; Check: WizardNotSilent

#ifdef WithExplorerExtension
#define UnregisterExplorerExtension "--unregister-explorer-extension"
[UninstallRun]
Filename: "{app}\tools\auto_update_helper.exe"; Parameters: "{#UnregisterExplorerExtension}"; RunOnceId: "RemoveExplorerCommandAppx"; Check: IsWindows11OrLater; Flags: waituntilterminated runhidden
#endif

; Use Windows' text document icon, not the icon of the user's default .txt editor.
#define TextFileIcon "{reg:HKLM\Software\Classes\SystemFileAssociations\text\DefaultIcon,|{sys}\shell32.dll%2c0}"

#define FileAssociation(str Extension, str FileType, int AlwaysShowExtension = 0) \
  'Root: HKCU; Subkey: "Software\Classes\.' + Extension + '\OpenWithProgids"; ValueType: none; ValueName: "' + RegValueName + '"; Flags: deletevalue uninsdeletevalue; Tasks: associatewithfiles' + NewLine + \
  'Root: HKCU; Subkey: "Software\Classes\.' + Extension + '\OpenWithProgids"; ValueType: string; ValueName: "' + RegValueName + '.' + Extension + '"; ValueData: ""; Flags: uninsdeletevalue; Tasks: associatewithfiles' + NewLine + \
  'Root: HKCU; Subkey: "Software\Classes\' + RegValueName + '.' + Extension + '"; ValueType: string; ValueName: ""; ValueData: "{cm:SourceFile,' + FileType + '}"; Flags: uninsdeletekey; Tasks: associatewithfiles' + NewLine + \
  'Root: HKCU; Subkey: "Software\Classes\' + RegValueName + '.' + Extension + '"; ValueType: string; ValueName: "AppUserModelID"; ValueData: "' + AppUserId + '"; Flags: uninsdeletekey; Tasks: associatewithfiles' + NewLine + \
  (AlwaysShowExtension ? 'Root: HKCU; Subkey: "Software\Classes\' + RegValueName + '.' + Extension + '"; ValueType: string; ValueName: "AlwaysShowExt"; ValueData: ""; Flags: uninsdeletekey; Tasks: associatewithfiles' + NewLine : '') + \
  'Root: HKCU; Subkey: "Software\Classes\' + RegValueName + '.' + Extension + '\DefaultIcon"; ValueType: expandsz; ValueName: ""; ValueData: "' + TextFileIcon + '"; Flags: uninsdeletekey; Tasks: associatewithfiles' + NewLine + \
  'Root: HKCU; Subkey: "Software\Classes\' + RegValueName + '.' + Extension + '\shell\open"; ValueType: string; ValueName: "Icon"; ValueData: """{app}\' + AppExeName + '.exe"""; Tasks: associatewithfiles' + NewLine + \
  'Root: HKCU; Subkey: "Software\Classes\' + RegValueName + '.' + Extension + '\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\' + AppExeName + '.exe"" ""%1"""; Tasks: associatewithfiles'

; PerceivedType describes the format, not Zed. Leave it on uninstall and let
; Explorer fall back to the text previewer only when no specific handler exists.
#define TextFileAssociation(str Extension, str FileType, int AlwaysShowExtension = 0) \
  FileAssociation(Extension, FileType, AlwaysShowExtension) + NewLine + \
  'Root: HKCU; Subkey: "Software\Classes\.' + Extension + '"; ValueType: string; ValueName: "PerceivedType"; ValueData: "text"; Flags: createvalueifdoesntexist; Tasks: associatewithfiles; Check: NeedsTextType(''.' + Extension + ''')'

[Registry]
#emit TextFileAssociation("ascx", "ASCX")
#emit TextFileAssociation("asp", "ASP")
#emit TextFileAssociation("aspx", "ASPX")
#emit TextFileAssociation("bash", "Bash")
#emit TextFileAssociation("bash_login", "Bash Login")
#emit TextFileAssociation("bash_logout", "Bash Logout")
#emit TextFileAssociation("bash_profile", "Bash Profile")
#emit TextFileAssociation("bashrc", "Bash RC")
#emit TextFileAssociation("bib", "BibTeX")
#emit TextFileAssociation("bowerrc", "Bower RC")
#emit TextFileAssociation("c++", "C++")
#emit TextFileAssociation("c", "C")
#emit TextFileAssociation("cc", "C++")
#emit FileAssociation("cfg", "Configuration")
#emit TextFileAssociation("cjs", "JavaScript")
#emit TextFileAssociation("clj", "Clojure")
#emit TextFileAssociation("cljs", "ClojureScript")
#emit TextFileAssociation("cljx", "CLJX")
#emit TextFileAssociation("clojure", "Clojure")
#emit TextFileAssociation("cls", "LaTeX")
#emit TextFileAssociation("code-workspace", "Code Workspace")
#emit TextFileAssociation("cmake", "CMake")
#emit TextFileAssociation("coffee", "CoffeeScript")
#emit FileAssociation("config", "Configuration")
#emit TextFileAssociation("containerfile", "Containerfile")
#emit TextFileAssociation("cpp", "C++")
#emit TextFileAssociation("cs", "C#")
#emit TextFileAssociation("cshtml", "CSHTML")
#emit TextFileAssociation("csproj", "C# Project")
#emit TextFileAssociation("css", "CSS")
#emit TextFileAssociation("csv", "Comma Separated Values")
#emit TextFileAssociation("csx", "C# Script")
#emit TextFileAssociation("ctp", "CakePHP Template")
#emit TextFileAssociation("cxx", "C++")
#emit TextFileAssociation("dart", "Dart")
#emit TextFileAssociation("diff", "Diff")
#emit TextFileAssociation("dockerfile", "Dockerfile")
#emit FileAssociation("dot", "Dot")
#emit TextFileAssociation("dtd", "Document Type Definition")
#emit TextFileAssociation("editorconfig", "Editor Config")
#emit TextFileAssociation("edn", "Extensible Data Notation")
#emit TextFileAssociation("erb", "Ruby")
#emit TextFileAssociation("eyaml", "Hiera Eyaml")
#emit TextFileAssociation("eyml", "Hiera Eyaml")
#emit FileAssociation("fs", "F#")
#emit TextFileAssociation("fsi", "F# Signature")
#emit TextFileAssociation("fsscript", "F# Script")
#emit TextFileAssociation("fsx", "F# Script")
#emit TextFileAssociation("gemspec", "Gemspec")
#emit TextFileAssociation("gitattributes", "Git Attributes", 1)
#emit TextFileAssociation("gitconfig", "Git Config", 1)
#emit TextFileAssociation("gitignore", "Git Ignore", 1)
#emit TextFileAssociation("go", "Go")
#emit TextFileAssociation("gradle", "Gradle")
#emit TextFileAssociation("groovy", "Groovy")
#emit TextFileAssociation("h", "C Header")
#emit TextFileAssociation("handlebars", "Handlebars")
#emit TextFileAssociation("hbs", "Handlebars")
#emit TextFileAssociation("h++", "C++ Header")
#emit TextFileAssociation("hh", "C++ Header")
#emit TextFileAssociation("hpp", "C++ Header")
#emit FileAssociation("htm", "HTML")
#emit FileAssociation("html", "HTML")
#emit TextFileAssociation("hxx", "C++ Header")
#emit TextFileAssociation("ini", "INI")
#emit TextFileAssociation("ipynb", "Jupyter")
#emit TextFileAssociation("jade", "Jade")
#emit TextFileAssociation("jav", "Java")
#emit TextFileAssociation("java", "Java")
#emit TextFileAssociation("js", "JavaScript")
#emit TextFileAssociation("jsx", "JavaScript")
#emit TextFileAssociation("jscsrc", "JSCS RC")
#emit TextFileAssociation("jshintrc", "JSHint RC")
#emit TextFileAssociation("jshtm", "JavaScript HTML Template")
#emit TextFileAssociation("json", "JSON")
#emit TextFileAssociation("jsp", "Java Server Pages")
#emit TextFileAssociation("less", "LESS")
#emit FileAssociation("log", "Log file")
#emit TextFileAssociation("lua", "Lua")
#emit TextFileAssociation("m", "Objective C")
#emit TextFileAssociation("makefile", "Makefile")
#emit TextFileAssociation("markdown", "Markdown")
#emit TextFileAssociation("md", "Markdown")
#emit FileAssociation("mdoc", "MDoc")
#emit TextFileAssociation("mdown", "Markdown")
#emit TextFileAssociation("mdtext", "Markdown")
#emit TextFileAssociation("mdtxt", "Markdown")
#emit TextFileAssociation("mdwn", "Markdown")
#emit TextFileAssociation("mk", "Makefile")
#emit TextFileAssociation("mkd", "Markdown")
#emit TextFileAssociation("mkdn", "Markdown")
#emit TextFileAssociation("ml", "OCaml")
#emit TextFileAssociation("mli", "OCaml")
#emit TextFileAssociation("mjs", "JavaScript")
#emit TextFileAssociation("npmignore", "NPM Ignore", 1)
#emit TextFileAssociation("php", "PHP")
#emit TextFileAssociation("phtml", "PHP HTML")
#emit TextFileAssociation("pl", "Perl")
#emit TextFileAssociation("pl6", "Perl 6")
#emit FileAssociation("plist", "Properties file")
#emit TextFileAssociation("pm", "Perl Module")
#emit FileAssociation("pm6", "Perl 6 Module")
#emit FileAssociation("pod", "Perl POD")
#emit FileAssociation("pp", "Perl")
#emit FileAssociation("profile", "Profile")
#emit TextFileAssociation("properties", "Properties")
#emit TextFileAssociation("ps1", "PowerShell")
#emit TextFileAssociation("psd1", "PowerShell Module Manifest")
#emit TextFileAssociation("psgi", "Perl CGI")
#emit TextFileAssociation("psm1", "PowerShell Module")
#emit TextFileAssociation("py", "Python")
#emit TextFileAssociation("pyi", "Python")
#emit TextFileAssociation("r", "R")
#emit TextFileAssociation("rb", "Ruby")
#emit TextFileAssociation("rhistory", "R History")
#emit TextFileAssociation("rprofile", "R Profile")
#emit TextFileAssociation("rs", "Rust")
#emit TextFileAssociation("rst", "Restructured Text")
#emit FileAssociation("rt", "Rich Text")
#emit TextFileAssociation("sass", "Sass")
#emit TextFileAssociation("scss", "Sass")
#emit TextFileAssociation("sh", "SH")
#emit FileAssociation("shtml", "SHTML")
#emit TextFileAssociation("sql", "SQL")
#emit FileAssociation("svg", "SVG")
#emit FileAssociation("t", "Perl")
#emit FileAssociation("tex", "LaTeX")
#emit FileAssociation("ts", "TypeScript")
#emit TextFileAssociation("toml", "Toml")
#emit TextFileAssociation("tsx", "TypeScript")
#emit TextFileAssociation("txt", "Text")
#emit FileAssociation("vb", "Visual Basic")
#emit TextFileAssociation("vue", "VUE")
#emit TextFileAssociation("wxi", "WiX Include")
#emit TextFileAssociation("wxl", "WiX Localization")
#emit TextFileAssociation("wxs", "WiX")
#emit TextFileAssociation("xaml", "XAML")
#emit FileAssociation("xhtml", "HTML")
#emit TextFileAssociation("xml", "XML")
#emit TextFileAssociation("yaml", "Yaml")
#emit TextFileAssociation("yml", "Yaml")
#emit TextFileAssociation("zsh", "ZSH")

Root: HKCU; Subkey: "Software\Classes\{#RegValueName}SourceFile"; ValueType: string; ValueName: ""; ValueData: "{cm:SourceFile,{#AppName}}"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#RegValueName}SourceFile\DefaultIcon"; ValueType: expandsz; ValueName: ""; ValueData: "{#TextFileIcon}"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#RegValueName}SourceFile\shell\open"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExeName}.exe"""
Root: HKCU; Subkey: "Software\Classes\{#RegValueName}SourceFile\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExeName}.exe"" ""%1"""

Root: HKCU; Subkey: "Software\Classes\Applications\{#AppExeName}.exe"; ValueType: none; ValueName: ""; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Applications\{#AppExeName}.exe\DefaultIcon"; ValueType: none; Flags: deletekey
Root: HKCU; Subkey: "Software\Classes\Applications\{#AppExeName}.exe\shell\open"; ValueType: string; ValueName: "Icon"; ValueData: """{app}\{#AppExeName}.exe"""
Root: HKCU; Subkey: "Software\Classes\Applications\{#AppExeName}.exe\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExeName}.exe"" ""%1"""

Root: HKCU; Subkey: "Software\Classes\{#RegValueName}ContextMenu"; ValueType: expandsz; ValueName: "Title"; ValueData: "{cm:OpenWithContextMenu,{#ShellNameShort}}"; Tasks: addcontextmenufiles; Flags: uninsdeletekey; Check: IsWindows11OrLater
; The classic per-target verb entries below are kept on Windows 11 too (not just pre-11) so that
; AddAppxPackage's registration of the modern Explorer context menu has something to fall back to
; (surfaced under "Show more options") when registering the package fails, instead of the menu entry vanishing.
Root: HKCU; Subkey: "Software\Classes\*\shell\{#RegValueName}"; ValueType: expandsz; ValueName: ""; ValueData: "{cm:OpenWithContextMenu,{#ShellNameShort}}"; Tasks: addcontextmenufiles; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\*\shell\{#RegValueName}"; ValueType: expandsz; ValueName: "Icon"; ValueData: "{app}\{#AppExeName}.exe"; Tasks: addcontextmenufiles
Root: HKCU; Subkey: "Software\Classes\*\shell\{#RegValueName}\command"; ValueType: expandsz; ValueName: ""; ValueData: """{app}\{#AppExeName}.exe"" ""%1"""; Tasks: addcontextmenufiles
Root: HKCU; Subkey: "Software\Classes\directory\shell\{#RegValueName}"; ValueType: expandsz; ValueName: ""; ValueData: "{cm:OpenWithContextMenu,{#ShellNameShort}}"; Tasks: addcontextmenufolders; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\directory\shell\{#RegValueName}"; ValueType: expandsz; ValueName: "Icon"; ValueData: "{app}\{#AppExeName}.exe"; Tasks: addcontextmenufolders
Root: HKCU; Subkey: "Software\Classes\directory\shell\{#RegValueName}\command"; ValueType: expandsz; ValueName: ""; ValueData: """{app}\{#AppExeName}.exe"" ""%V"""; Tasks: addcontextmenufolders
Root: HKCU; Subkey: "Software\Classes\directory\background\shell\{#RegValueName}"; ValueType: expandsz; ValueName: ""; ValueData: "{cm:OpenWithContextMenu,{#ShellNameShort}}"; Tasks: addcontextmenufolders; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\directory\background\shell\{#RegValueName}"; ValueType: expandsz; ValueName: "Icon"; ValueData: "{app}\{#AppExeName}.exe"; Tasks: addcontextmenufolders
Root: HKCU; Subkey: "Software\Classes\directory\background\shell\{#RegValueName}\command"; ValueType: expandsz; ValueName: ""; ValueData: """{app}\{#AppExeName}.exe"" ""%V"""; Tasks: addcontextmenufolders
Root: HKCU; Subkey: "Software\Classes\Drive\shell\{#RegValueName}"; ValueType: expandsz; ValueName: ""; ValueData: "{cm:OpenWithContextMenu,{#ShellNameShort}}"; Tasks: addcontextmenufolders; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Drive\shell\{#RegValueName}"; ValueType: expandsz; ValueName: "Icon"; ValueData: "{app}\{#AppExeName}.exe"; Tasks: addcontextmenufolders
Root: HKCU; Subkey: "Software\Classes\Drive\shell\{#RegValueName}\command"; ValueType: expandsz; ValueName: ""; ValueData: """{app}\{#AppExeName}.exe"" ""%V"""; Tasks: addcontextmenufolders

; Environment
Root: HKCU; Subkey: "Environment"; ValueType: expandsz; ValueName: "Path"; ValueData: "{code:AddToPath|{app}\bin}"; Tasks: addtopath; Check: NeedsAddToPath(ExpandConstant('{app}\bin'))

; The app registers this when it first shows a notification (gpui_platform_windows'
; system_notifications.rs); written here too so uninstalling removes it.
Root: HKCU; Subkey: "Software\Classes\AppUserModelId\{#AppUserId}"; ValueType: string; ValueName: "DisplayName"; ValueData: "{#AppDisplayName}"; Flags: uninsdeletekey

; URI Scheme. branding::CURRENT.url_scheme; the app reads it as its internal
; zed:// form. The zed scheme itself is left to an official Zed install.
Root: HKCU; Subkey: "Software\Classes\forgekairos"; ValueType: "string"; ValueData: "URL:forgekairos Protocol"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\forgekairos"; ValueType: "string"; ValueName: "URL Protocol"; ValueData: ""
Root: HKCU; Subkey: "Software\Classes\forgekairos\DefaultIcon"; ValueType: "string"; ValueData: """{app}\{#AppExeName}.exe"",-1"
Root: HKCU; Subkey: "Software\Classes\forgekairos\shell\open\command"; ValueType: "string"; ValueData: """{app}\{#AppExeName}.exe"" ""%1"""

[Code]
function NeedsTextType(Extension: String): Boolean;
begin
  // createvalueifdoesntexist only checks HKCU. Don't shadow a machine-wide type.
  Result := not RegValueExists(HKLM, 'Software\Classes\' + Extension, 'PerceivedType');
end;

function WizardNotSilent(): Boolean;
begin
  Result := not WizardSilent();
end;

function IsWindows11OrLater(): Boolean;
begin
  Result := (GetWindowsVersion >= $0A0055F0);
end;

// https://stackoverflow.com/a/23838239/261019
procedure Explode(var Dest: TArrayOfString; Text: String; Separator: String);
var
  i, p: Integer;
begin
  i := 0;
  repeat
    SetArrayLength(Dest, i+1);
    p := Pos(Separator,Text);
    if p > 0 then begin
      Dest[i] := Copy(Text, 1, p-1);
      Text := Copy(Text, p + Length(Separator), Length(Text));
      i := i + 1;
    end else begin
      Dest[i] := Text;
      Text := '';
    end;
  until Length(Text)=0;
end;

function NeedsAddToPath(path: string): boolean;
var
  OrigPath: string;
begin
  if not RegQueryStringValue(HKCU, 'Environment', 'Path', OrigPath)
  then begin
    Result := True;
    exit;
  end;
  Result := Pos(';' + path + ';', ';' + OrigPath + ';') = 0;
end;

function AddToPath(path: string): string;
var
  OrigPath: string;
begin
  RegQueryStringValue(HKCU, 'Environment', 'Path', OrigPath)

  if (Length(OrigPath) > 0) and (OrigPath[Length(OrigPath)] = ';') then
    Result := OrigPath + path
  else
    Result := OrigPath + ';' + path
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Path: string;
  InstalledPath: string;
  Parts: TArrayOfString;
  NewPath: string;
  i: Integer;
begin
  if not CurUninstallStep = usUninstall then begin
    exit;
  end;
  if not RegQueryStringValue(HKCU, 'Environment', 'Path', Path)
  then begin
    exit;
  end;
  NewPath := '';
  InstalledPath := ExpandConstant('{app}\bin')
  Explode(Parts, Path, ';');
  for i:=0 to GetArrayLength(Parts)-1 do begin
    if CompareText(Parts[i], InstalledPath) <> 0 then begin
      NewPath := NewPath + Parts[i];

      if i < GetArrayLength(Parts) - 1 then begin
        NewPath := NewPath + ';';
      end;
    end;
  end;
  RegWriteExpandStringValue(HKCU, 'Environment', 'Path', NewPath);
end;

// https://docs.microsoft.com/en-us/windows-server/administration/windows-commands/icacls
// https://docs.microsoft.com/en-US/windows/security/identity-protection/access-control/security-identifiers
procedure DisableAppDirInheritance();
var
  ResultCode: Integer;
  Permissions: string;
begin
  Permissions := '/grant:r "*S-1-5-18:(OI)(CI)F" /grant:r "*S-1-5-32-544:(OI)(CI)F" /grant:r "*S-1-5-11:(OI)(CI)RX" /grant:r "*S-1-5-32-545:(OI)(CI)RX"';

  Permissions := Permissions + Format(' /grant:r "*S-1-3-0:(OI)(CI)F" /grant:r "%s:(OI)(CI)F"', [GetUserNameString()]);

  Exec(ExpandConstant('{sys}\icacls.exe'), ExpandConstant('"{app}" /inheritancelevel:r ') + Permissions, '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

#ifdef WithExplorerExtension
function RunAppxHelper(Argument: String): Boolean;
var
  ResultCode: Integer;
begin
  Result := Exec(ExpandConstant('{app}\tools\auto_update_helper.exe'), Argument, '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  if not Result then
    Log(Format('Could not start Explorer extension helper: %s', [SysErrorMessage(ResultCode)]))
  else if ResultCode <> 0 then begin
    Log(Format('Explorer extension %s failed (exit code %d)', [Argument, ResultCode]));
    Result := False;
  end;
end;

procedure AddAppxPackage();
begin
  if WizardIsTaskSelected('addcontextmenufiles') then begin
    // Registering fails for an unsigned package on a machine that rejects sideloading.
    // Leave the classic registry entries in place then: they still work under "Show more
    // options" on Windows 11, so the context menu isn't simply missing.
    if not RunAppxHelper('--register-explorer-extension') then
      exit;
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\*\shell\{#RegValueName}');
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\directory\shell\{#RegValueName}');
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\directory\background\shell\{#RegValueName}');
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\Drive\shell\{#RegValueName}');
  end;
end;

procedure RemoveAppxPackage();
begin
  if not RunAppxHelper('{#UnregisterExplorerExtension}') then
    exit;
  // Older installations registered these files relative to the appx subdirectory.
  DeleteFile(ExpandConstant('{app}\appx\zed_explorer_command_injector.appx'));
  DeleteFile(ExpandConstant('{app}\appx\zed_explorer_command_injector.dll'));
  if not WizardIsTaskSelected('addcontextmenufiles') then begin
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\{#RegValueName}ContextMenu');
  end;
end;
#endif

function SwitchHasValue(Name: string; Value: string): Boolean;
begin
  Result := CompareText(ExpandConstant('{param:' + Name + '}'), Value) = 0;
end;

function IsUpdating(): Boolean;
begin
  Result := SwitchHasValue('update', 'true') and WizardSilent();
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
  begin
    if IsUpdating() then
    begin
      SaveStringToFile(ExpandConstant('{app}\updates\versions.txt'), '{#Version}' + #13#10, True);
    end
  end;
end;

function LaunchesLegacyExecutable(Subkey: string): Boolean;
var
  Command: string;
begin
  Result := RegQueryStringValue(HKCU, Subkey, '', Command)
    and (Pos(Lowercase(ExpandConstant('{app}\Zed.exe')), Lowercase(Command)) > 0);
end;

// A build from before the rename registered upstream's zed scheme and
// Applications\Zed.exe for {app}\Zed.exe, which this install no longer has.
// An official Zed registers the same keys, so they are only removed while they
// still launch this install's old executable.
procedure RemoveLegacyRegistration();
#if LegacyRegValueName != ""
var
  Classes: TArrayOfString;
  Prefix: string;
  Extension: string;
  i: Integer;
#endif
begin
  if LaunchesLegacyExecutable('Software\Classes\zed\shell\open\command') then
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\zed');
  if LaunchesLegacyExecutable('Software\Classes\Applications\Zed.exe\shell\open\command') then
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\Applications\Zed.exe');
#if LegacyRegValueName != ""
  Prefix := '{#LegacyRegValueName}.';
  if RegGetSubkeyNames(HKCU, 'Software\Classes', Classes) then begin
    for i := 0 to GetArrayLength(Classes) - 1 do begin
      if CompareText(Copy(Classes[i], 1, Length(Prefix)), Prefix) = 0 then begin
        Extension := Copy(Classes[i], Length(Prefix) + 1, Length(Classes[i]));
        RegDeleteValue(HKCU, 'Software\Classes\.' + Extension + '\OpenWithProgids', Classes[i]);
        RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\' + Classes[i]);
      end;
    end;
  end;
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\{#LegacyRegValueName}SourceFile');
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\{#LegacyRegValueName}ContextMenu');
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\*\shell\{#LegacyRegValueName}');
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\directory\shell\{#LegacyRegValueName}');
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\directory\background\shell\{#LegacyRegValueName}');
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\Drive\shell\{#LegacyRegValueName}');
#endif
end;

<event('CurStepChanged')>
procedure RemoveLegacyRegistrationAfterInstall(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
    RemoveLegacyRegistration();
end;

// An install updated in place from a build before the rename keeps that
// build's uninstall log, which deletes the zed scheme and Applications\Zed.exe
// and removes the context menu package under upstream's identity. When those
// belong to an official Zed by then, they are put back once uninstalling is
// done.
var
  PreservedScheme: Boolean;
  PreservedSchemeName: string;
  PreservedSchemeIcon: string;
  PreservedSchemeCommand: string;
  PreservedApplication: Boolean;
  PreservedApplicationIcon: string;
  PreservedApplicationCommand: string;
  OfficialContextMenuPackage: string;
  OfficialContextMenuLocation: string;

#if LegacyRegValueName != ""
function OfficialZedInstallLocation(): string;
var
  Uninstall: string;
begin
  Result := '';
  // The uninstall entry of upstream's stable AppId; this fork's installers
  // use their own. An install for all users is registered under HKLM.
  Uninstall := 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{2DB0DA96-CA55-49BB-AF4F-64AF36A86712}_is1';
  if not RegQueryStringValue(HKCU, Uninstall, 'InstallLocation', Result) then
    if not RegQueryStringValue(HKLM, Uninstall, 'InstallLocation', Result) then
      Result := '';
end;
#endif

<event('CurUninstallStepChanged')>
procedure PreserveOfficialZedRegistration(CurUninstallStep: TUninstallStep);
var
  ResultCode: Integer;
#if LegacyRegValueName != ""
  Location: string;
#endif
begin
  if CurUninstallStep = usUninstall then begin
    PreservedScheme := RegKeyExists(HKCU, 'Software\Classes\zed')
      and not LaunchesLegacyExecutable('Software\Classes\zed\shell\open\command');
    if PreservedScheme then begin
      RegQueryStringValue(HKCU, 'Software\Classes\zed', '', PreservedSchemeName);
      RegQueryStringValue(HKCU, 'Software\Classes\zed\DefaultIcon', '', PreservedSchemeIcon);
      RegQueryStringValue(HKCU, 'Software\Classes\zed\shell\open\command', '', PreservedSchemeCommand);
    end;
    PreservedApplication := RegKeyExists(HKCU, 'Software\Classes\Applications\Zed.exe')
      and not LaunchesLegacyExecutable('Software\Classes\Applications\Zed.exe\shell\open\command');
    if PreservedApplication then begin
      RegQueryStringValue(HKCU, 'Software\Classes\Applications\Zed.exe\shell\open', 'Icon', PreservedApplicationIcon);
      RegQueryStringValue(HKCU, 'Software\Classes\Applications\Zed.exe\shell\open\command', '', PreservedApplicationCommand);
    end;
    OfficialContextMenuPackage := '';
#if LegacyRegValueName != ""
    // Upstream's installer keeps this key only while its context menu package
    // is meant to be registered.
    Location := OfficialZedInstallLocation();
    if IsWindows11OrLater() and (Location <> '') and RegKeyExists(HKCU, 'Software\Classes\ZedContextMenu') then begin
      // Since 1.34 upstream registers appx\Zed.appx against the install directory;
      // before that, its package was registered against the appx directory.
      OfficialContextMenuPackage := AddBackslash(Location) + 'appx\Zed.appx';
      OfficialContextMenuLocation := RemoveBackslashUnlessRoot(Location);
      if not FileExists(OfficialContextMenuPackage) then begin
        OfficialContextMenuPackage := AddBackslash(Location) + 'appx\zed_explorer_command_injector.appx';
        OfficialContextMenuLocation := ExtractFileDir(OfficialContextMenuPackage);
      end;
    end;
#endif
  end else if CurUninstallStep = usPostUninstall then begin
    if PreservedScheme and not RegKeyExists(HKCU, 'Software\Classes\zed') then begin
      RegWriteStringValue(HKCU, 'Software\Classes\zed', '', PreservedSchemeName);
      RegWriteStringValue(HKCU, 'Software\Classes\zed', 'URL Protocol', '');
      if PreservedSchemeIcon <> '' then
        RegWriteStringValue(HKCU, 'Software\Classes\zed\DefaultIcon', '', PreservedSchemeIcon);
      RegWriteStringValue(HKCU, 'Software\Classes\zed\shell\open\command', '', PreservedSchemeCommand);
    end;
    if PreservedApplication and not RegKeyExists(HKCU, 'Software\Classes\Applications\Zed.exe') then begin
      RegWriteStringValue(HKCU, 'Software\Classes\Applications\Zed.exe\shell\open', 'Icon', PreservedApplicationIcon);
      RegWriteStringValue(HKCU, 'Software\Classes\Applications\Zed.exe\shell\open\command', '', PreservedApplicationCommand);
    end;
    if (OfficialContextMenuPackage <> '') and FileExists(OfficialContextMenuPackage) then begin
      // Registering a package that is still registered is a no-op.
      ShellExec('', 'powershell.exe', '-Command ' + AddQuotes('Add-AppxPackage -Path ''' + OfficialContextMenuPackage + ''' -ExternalLocation ''' + OfficialContextMenuLocation + ''''), '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    end;
  end;
end;

function GetAppMutex(Param: string): string;
begin
  if IsUpdating() then
    Result := ''
  else
    Result := '{#AppMutex},{#AppLegacyMutex}';
end;

function GetInstallDir(Param: string): string;
begin
  if IsUpdating() then
    Result := ExpandConstant('{app}\install')
  else
    Result := ExpandConstant('{app}');
end;
