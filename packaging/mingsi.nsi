; 明思音乐 · Windows 安装包脚本(NSIS 3)
;
; 形态与参考稿一致:每用户安装,不弹 UAC,卸载信息写进当前用户的「应用和功能」。
; 路径与版本由 packaging/package-windows.ps1 用 /D 传进来,别在脚本里写死。
;   /DVERSION=0.1.0  /DSTAGE=<暂存目录>  /DOUTFILE=<setup.exe 完整路径>  /DESTSIZE=<KB>
!include "MUI2.nsh"

!ifndef VERSION
  !define VERSION "0.0.0"
!endif
!ifndef STAGE
  !error "需要 /DSTAGE=<暂存目录>"
!endif
!ifndef OUTFILE
  !define OUTFILE "mingsi-music-setup.exe"
!endif
!ifndef ESTSIZE
  !define ESTSIZE "0"
!endif

!define APP_NAME "明思音乐"
!define APP_SLUG "mingsi-music"
!define PUBLISHER "maqiu"
!define EXE_NAME "mingsi-app.exe"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_SLUG}"

Name "${APP_NAME}"
OutFile "${OUTFILE}"
Unicode True
BrandingText "${APP_NAME} ${VERSION}"

; 只装给当前用户:目录落在 %LOCALAPPDATA%,卸载信息落在 HKCU,全程不需要管理员。
InstallDir "$LOCALAPPDATA\Programs\${APP_SLUG}"
InstallDirRegKey HKCU "${UNINSTALL_KEY}" "InstallLocation"
RequestExecutionLevel user
SetCompressor /SOLID lzma

!define MUI_ABORTWARNING
!define MUI_ICON "${NSISDIR}\Contrib\Graphics\Icons\modern-install.ico"
!define MUI_UNICON "${NSISDIR}\Contrib\Graphics\Icons\modern-uninstall.ico"
!define MUI_COMPONENTSPAGE_SMALLDESC

; 许可页把仓库里的 LICENSE 原文摊开,顺手把免责边界指到包内文件,不在安装过程里省略。
!define MUI_PAGE_HEADER_SUBTEXT "非官方实验性客户端 · 仅当前用户安装"
; 换行用 NSIS 的控制字符常量 $\r$\n,写成 ${\r} 会被当成未知变量忽略掉。
!define MUI_LICENSEPAGE_TEXT_TOP "继续安装即表示你已阅读并接受 GNU Affero 通用公共许可证第 3 版。$\r$\n$\r$\n本程序与各音乐平台无隶属或合作关系,登录与播放用的是你自己合法持有的账号;边界与禁止用途见安装目录内 docs 下的免责声明。"
!define MUI_LICENSEPAGE_BUTTON "我接受(&A)"
!define MUI_DIRECTORYPAGE_TEXT_TOP "安装位置只影响程序本体:曲库、播放历史与登录会话始终写在 %APPDATA% 下的 mingsi-music。"
!define MUI_FINISHPAGE_RUN "$INSTDIR\${EXE_NAME}"
!define MUI_FINISHPAGE_RUN_TEXT "立即启动${APP_NAME}"
!define MUI_FINISHPAGE_TEXT "${APP_NAME} ${VERSION} 已装好。$\r$\n$\r$\n华为音源已随包装在 plugins\huawei,无需另行导入。$\r$\n登录要调用系统里的 Microsoft Edge 完成授权回调;机器上没有 Edge 时登录会失败,离线曲库仍可浏览。"
!define MUI_UNTEXT_CONFIRM_TEXT "卸载只删程序本体,不会动 %APPDATA% 下 mingsi-music 里的曲库、播放历史与登录会话。"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_LICENSE "${STAGE}\LICENSE"
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_UNPAGE_FINISH

!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

!insertmacro MUI_RESERVEFILE_LANGDLL

; 文件属性里的版本信息:右键 setup.exe 能看到名字与版本,不靠签名。
; 得放在 MUI_LANGUAGE 之后:${LANG_ENGLISH} 这类常量是语言宏带进来的,提前用会报
; “not a valid language code”。每条都得显式写 /LANG:省掉时默认会算到最后那个语言
; (这里是 English)头上,再碰 English 那组就变成重定义。少了 FileVersion 这类键会报 9100。
VIProductVersion "${VERSION}.0"
VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "ProductName" "${APP_NAME}"
VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "FileDescription" "${APP_NAME} ${VERSION} 安装程序"
VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "LegalCopyright" "Copyleft ${PUBLISHER} · 本程序为 AGPL-3.0-only 自由软件"
VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "CompanyName" "${PUBLISHER}"
VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "OriginalFilename" "mingsi-music-setup.exe"
VIAddVersionKey /LANG=${LANG_ENGLISH} "ProductName" "mingsi-music"
VIAddVersionKey /LANG=${LANG_ENGLISH} "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "FileDescription" "mingsi-music ${VERSION} installer"
VIAddVersionKey /LANG=${LANG_ENGLISH} "LegalCopyright" "Copyleft ${PUBLISHER} - AGPL-3.0-only"
VIAddVersionKey /LANG=${LANG_ENGLISH} "CompanyName" "${PUBLISHER}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "OriginalFilename" "mingsi-music-setup.exe"

Section "程序本体" SecMain
  SectionIn RO
  SetOutPath "$INSTDIR"

  ; 宿主与随包音源:plugins\huawei\{source.json,bin\*.exe} 是宿主自动发现的打包形态。
  File "${STAGE}\${EXE_NAME}"
  SetOutPath "$INSTDIR\plugins\huawei"
  File "${STAGE}\plugins\huawei\source.json"
  SetOutPath "$INSTDIR\plugins\huawei\bin"
  File "${STAGE}\plugins\huawei\bin\mingsi-source-huawei.exe"

  ; 许可证与免责随包交付,卸载时一并摘掉。
  SetOutPath "$INSTDIR"
  File "${STAGE}\LICENSE"
  File "${STAGE}\NOTICE"
  SetOutPath "$INSTDIR\docs"
  File "${STAGE}\docs\DISCLAIMER.md"
  File "${STAGE}\docs\icons.LICENSE.txt"
  SetOutPath "$INSTDIR"

  ; 开始菜单:主程序与卸载各一条。
  CreateDirectory "$SMPROGRAMS\${APP_NAME}"
  CreateShortcut "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk" "$INSTDIR\${EXE_NAME}" "" "$INSTDIR\${EXE_NAME}" 0
  CreateShortcut "$SMPROGRAMS\${APP_NAME}\卸载${APP_NAME}.lnk" "$INSTDIR\uninstall.exe"

  WriteUninstaller "$INSTDIR\uninstall.exe"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\${EXE_NAME}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "Publisher" "${PUBLISHER}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "${UNINSTALL_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "EstimatedSize" ${ESTSIZE}
SectionEnd

; 默认不勾:桌面这颗由用户自己决定,别替人整理桌面。
Section /o "创建桌面快捷方式" SecDesktop
  CreateShortcut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\${EXE_NAME}" "" "$INSTDIR\${EXE_NAME}" 0
SectionEnd

LangString DESC_SecMain ${LANG_ENGLISH} "Host executable plus the bundled Huawei source plugin."
LangString DESC_SecMain ${LANG_SIMPCHINESE} "宿主程序与随包华为音源插件。"
LangString DESC_SecDesktop ${LANG_ENGLISH} "Create a desktop shortcut."
LangString DESC_SecDesktop ${LANG_SIMPCHINESE} "在桌面放一个启动快捷方式。"

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecMain} $(DESC_SecMain)
  !insertmacro MUI_DESCRIPTION_TEXT ${SecDesktop} $(DESC_SecDesktop)
!insertmacro MUI_FUNCTION_DESCRIPTION_END

; 卸载段:名字前带减号才算卸载段,否则它会当成安装段出现在勾选列表里。
Section -Uninstall
  Delete "$INSTDIR\${EXE_NAME}"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\NOTICE"
  Delete "$INSTDIR\uninstall.exe"
  Delete "$INSTDIR\plugins\huawei\source.json"
  Delete "$INSTDIR\plugins\huawei\bin\mingsi-source-huawei.exe"
  Delete "$INSTDIR\docs\DISCLAIMER.md"
  Delete "$INSTDIR\docs\icons.LICENSE.txt"
  RMDir "$INSTDIR\plugins\huawei\bin"
  RMDir "$INSTDIR\plugins\huawei"
  RMDir "$INSTDIR\plugins"
  RMDir "$INSTDIR\docs"
  ; 空则删:本机数据在 %APPDATA%,这里一个字节都不碰。
  RMDir "$INSTDIR"

  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\卸载${APP_NAME}.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"
  Delete "$DESKTOP\${APP_NAME}.lnk"
  DeleteRegKey HKCU "${UNINSTALL_KEY}"
SectionEnd
