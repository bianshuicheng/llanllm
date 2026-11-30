; LLanLLM 被控端安装器钩子（Tauri NSIS installerHooks，perMachine 提权运行）
;
; 注入格式 v3（与 src-tauri/src/common/bootstrap.rs 同步定义，尾部有单测钉死契约）：
;   [原始安装器字节][config JSON(utf8)][主控IP ascii][json_len 6位十进制][ip_len 4位十进制]["LLANCFG3"]
;   定长尾部 18 字节、magic 在最末 → 从文件末尾倒读即可同时完成识别与定位，
;   不需要任何偏移量推算（v2 的 magic 不在末尾、钩子偏移写错，导致 v0.1.0 的
;   「导出→安装→自动配对」从未生效）。
;
; POSTINSTALL：
;   1. 识别尾部 → 写出 config.json（被控端启动时读取，凭引导码自动入网）
;   2. 据主控 IP 添加防火墙规则：RPC 50052 仅允许主控 IP，profile=any（全部网络类型）
; PREUNINSTALL：杀进程、删规则、删注入配置文件（先于模板删除文件执行）。
; 注意：NSIS 只提供 $0-$9 / $R0-$R9 变量。

; 注册 StrFunc 的行尾裁剪宏（模板已 include StrFunc.nsh）
${StrTrimNewLines}

; 剥掉变量里的前导零（破坏式修改）。**NSIS IntOp 把前导零当八进制解析**
; （"000239" → "00023" 的八进制 = 19！），注入长度必须先剥零再 IntOp。
!macro LLanStripZeros var
  ${Do}
    StrCpy $R8 ${var} 1 0
    ${If} $R8 == "0"
      StrLen $R9 ${var}
      ${If} $R9 <= 1
        StrCpy ${var} "0"
        ${Break}
      ${EndIf}
      IntOp $R9 $R9 - 1
      StrCpy ${var} ${var} $R9 1
    ${Else}
      ${Break}
    ${EndIf}
  ${Loop}
!macroend

; 读安装器尾部定长 18 字节：$1=json_len(6位) $2=ip_len(4位) $3=magic(8字符)
; 输入：$0 = 文件句柄，已 FileSeek -18 END
!macro LLanReadTail
  StrCpy $1 ""
  ${For} $R0 1 6
    FileReadByte $0 $R1
    IntFmt $R1 "%c" $R1
    StrCpy $1 "$1$R1"
  ${Next}
  StrCpy $2 ""
  ${For} $R0 1 4
    FileReadByte $0 $R1
    IntFmt $R1 "%c" $R1
    StrCpy $2 "$2$R1"
  ${Next}
  StrCpy $3 ""
  ${For} $R0 1 8
    FileReadByte $0 $R1
    IntFmt $R1 "%c" $R1
    StrCpy $3 "$3$R1"
  ${Next}
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ; VC++ 运行库系统级安装（仅当 System32 缺失时）：本程序自带 side-by-side DLL
  ; 已可自足，这一步让系统全局也有运行库（兼容 GPU 后端等外部组件）
  ${IfNot} ${FileExists} "$SYSDIR\msvcp140.dll"
    ${If} ${FileExists} "$INSTDIR\runtime\vc_redist.x64.exe"
      DetailPrint "正在安装 VC++ 运行库（静默）…"
      nsExec::ExecToLog '"$INSTDIR\runtime\vc_redist.x64.exe" /install /quiet /norestart'
      Pop $2
    ${EndIf}
  ${EndIf}

  ClearErrors
  FileOpen $0 "$EXEPATH" r
  ${IfNot} ${Errors}
    FileSeek $0 -18 END
    !insertmacro LLanReadTail
    ${If} $3 == "LLANCFG3"
      ; 先剥前导零：IntOp 会把 "000239" 当八进制（实际=19），导致 seek 偏移全错
      !insertmacro LLanStripZeros $1
      !insertmacro LLanStripZeros $2
      IntOp $4 $1 + 0   ; json_len（十进制 ASCII → 数字）
      IntOp $5 $2 + 0   ; ip_len
      IntOp $6 $4 + $5
      IntOp $6 $6 + 18
      FileSeek $0 -$6 END
      ; 写 config.json（引导配置，被控端启动读取）
      FileOpen $R2 "$INSTDIR\config.json" w
      ${IfNot} ${Errors}
        ${For} $R0 1 $4
          FileReadByte $0 $R1
          FileWriteByte $R2 $R1
        ${Next}
        FileClose $R2
      ${EndIf}
      ; 写 config-ip.txt（防火墙规则用）
      FileOpen $R3 "$INSTDIR\config-ip.txt" w
      ${IfNot} ${Errors}
        ${For} $R0 1 $5
          FileReadByte $0 $R1
          FileWriteByte $R3 $R1
        ${Next}
        FileClose $R3
      ${EndIf}
      ; 调试转储（E2E 诊断用；卸载钩子会清理）
      FileOpen $R5 "$INSTDIR\hook-debug.txt" w
      ${IfNot} ${Errors}
        FileWrite $R5 "magic=[$3] jlen_digits=[$1] ilen_digits=[$2] json_len=[$4] ip_len=[$5] total=[$6]$\r$\n"
        FileWrite $R5 "exe=$EXEPATH$\r$\n"
        FileWrite $R5 "instdir=$INSTDIR$\r$\n"
        FileClose $R5
      ${EndIf}
    ${EndIf}
    FileClose $0
  ${EndIf}

  ; 防火墙：RPC 50052 仅允许主控 IP（无注入 IP 时兜底本网段），全部网络类型
  StrCpy $R4 "localsubnet"
  ${If} ${FileExists} "$INSTDIR\config-ip.txt"
    ClearErrors
    FileOpen $R3 "$INSTDIR\config-ip.txt" r
    ${IfNot} ${Errors}
      FileRead $R3 $R4
      FileClose $R3
      ${StrTrimNewLines} $R4 $R4
    ${EndIf}
  ${EndIf}
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LLanLLM Agent RPC"'
  Pop $2
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="LLanLLM Agent RPC" dir=in action=allow protocol=TCP localport=50052 remoteip=$R4 profile=any'
  Pop $2

  ; 静默安装（主控推送自动更新）完成后自动启动新版本；
  ; 交互安装走 finish 页的「运行程序」勾选，不冲突。
  ${If} ${Silent}
    Exec '"$INSTDIR\${MAINBINARYNAME}.exe"'
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  nsExec::ExecToLog 'taskkill /F /IM ggml-rpc-server.exe'
  Pop $2
  nsExec::ExecToLog 'taskkill /F /IM ${MAINBINARYNAME}.exe'
  Pop $2
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LLanLLM Agent RPC"'
  Pop $2
  Delete "$INSTDIR\config.json"
  Delete "$INSTDIR\config-ip.txt"
  Delete "$INSTDIR\hook-debug.txt"
!macroend
