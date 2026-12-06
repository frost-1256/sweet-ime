#!/usr/bin/env bash
set -euo pipefail

apk=${1:?pass the built Sweet IME APK}
package=io.github.sweetime
ime="$package/.SweetIme"

adb install -g "$apk"
adb logcat -c
adb shell input keyevent KEYCODE_WAKEUP
adb shell wm dismiss-keyguard
adb shell settings put secure show_ime_with_hard_keyboard 1
# The input method service registers the new IME shortly after the install returns.
for ((attempt = 0; attempt < 30; attempt++)); do
    if adb shell ime list -a -s | tr -d '\r' | grep -qx "$ime"; then
        break
    fi
    sleep 1
done
adb shell ime enable "$ime"
adb shell ime set "$ime"
[[ $(adb shell settings get secure default_input_method | tr -d '\r') == "$ime" ]]
adb shell am start -W -n "$package/.SettingsActivity"

adb shell uiautomator dump /sdcard/sweet-ime-smoke.xml
position=$(adb shell cat /sdcard/sweet-ime-smoke.xml | python3 -c '
import re
import sys
import xml.etree.ElementTree as ET

for field in ET.parse(sys.stdin).iter("node"):
    if field.get("package") == "io.github.sweetime" and field.get("class") == "android.widget.EditText":
        left, top, right, bottom = map(int, re.findall(r"\d+", field.get("bounds", "")))
        print((left + right) // 2, (top + bottom) // 2)
        break
else:
    sys.exit("Sweet IME settings did not show its test field")
')
read -r x y <<< "$position"
adb shell input tap "$x" "$y"

for ((attempt = 0; attempt < 30; attempt++)); do
    log=$(adb logcat -d -s SweetIME:I)
    if [[ "$log" == *"dictionary loaded: true"* ]]; then
        printf '%s\n' 'Sweet IME loaded its dictionary on the emulator'
        break
    fi
    sleep 1
done
if [[ "$log" != *"dictionary loaded: true"* ]]; then
    adb logcat -d -s SweetIME:V AndroidRuntime:E
    printf '%s\n' 'Sweet IME did not load its dictionary' >&2
    exit 1
fi

wait_for_state() {
    local pattern=$1
    shift
    local attempt state
    for ((attempt = 0; attempt < 30; attempt++)); do
        state=$(adb shell dumpsys "$@")
        if [[ "$state" =~ $pattern ]]; then
            return 0
        fi
        sleep 0.25
    done
    printf 'Expected Android input state: %s\n' "$pattern" >&2
    exit 1
}

# Closing the soft keyboard leaves the same editor focused. Hardware keys
# should keep the reading composing and open the standalone candidate row.
wait_for_state 'mInputViewStarted=true' activity service "$ime"
adb shell input keyevent KEYCODE_BACK
wait_for_state 'mInputStarted=true mInputViewStarted=false' activity service "$ime"
adb shell input keyevent KEYCODE_KANA
adb shell input keyevent KEYCODE_K KEYCODE_A KEYCODE_I KEYCODE_G KEYCODE_I
wait_for_state 'mCursorCandStart=0 mCursorCandEnd=[1-9]' input_method
adb shell input keyevent KEYCODE_SPACE
# Check the window manager's input visibility. The IME service can report
# that its legacy candidates view started while the surface is still hidden.
wait_for_state 'mInputShown=true' input_method
wait_for_state 'mCursorCandStart=0 mCursorCandEnd=[1-9]' input_method
adb shell input keyevent KEYCODE_ENTER
wait_for_state 'mCursorCandStart=-1 mCursorCandEnd=-1' input_method
# The floating candidate window hides its list but stays, so the navigation
# bar and the app's layout do not change between words.
wait_for_state 'mInputShown=true' input_method

adb shell uiautomator dump /sdcard/sweet-ime-smoke.xml
adb shell cat /sdcard/sweet-ime-smoke.xml | python3 -c '
import sys
import xml.etree.ElementTree as ET

for field in ET.parse(sys.stdin).iter("node"):
    if field.get("package") == "io.github.sweetime" and field.get("class") == "android.widget.EditText":
        actual = field.get("text")
        if actual == "会議":
            break
        sys.exit(f"Expected the committed conversion 会議, got {actual!r}")
else:
    sys.exit("Sweet IME settings lost its test field")
'
printf '%s\n' 'Sweet IME converted and committed physical keyboard input'

# Phones hide the soft keys while a hardware keyboard is attached. The field
# still asks for the IME, which shows no keys and then the candidate row once
# there are candidates. CI gives the emulator a hardware keyboard for this.
# Close the window left from the pass above, so this pass starts fresh.
adb shell input keyevent KEYCODE_BACK
wait_for_state 'mInputShown=false' input_method
adb shell settings put secure show_ime_with_hard_keyboard 0
adb shell input tap "$x" "$y"
wait_for_state 'mShowInputRequested=true' input_method
wait_for_state 'mIsInputViewShown=false' input_method
adb shell input keyevent KEYCODE_MOVE_END
adb shell input keyevent KEYCODE_K KEYCODE_A KEYCODE_I KEYCODE_G KEYCODE_I
wait_for_state 'mCursorCandStart=[0-9]+ mCursorCandEnd=[1-9]' input_method
wait_for_state 'mIsInputViewShown=true' input_method
adb shell input keyevent KEYCODE_SPACE
adb shell input keyevent KEYCODE_ENTER
wait_for_state 'mCursorCandStart=-1 mCursorCandEnd=-1' input_method

adb shell uiautomator dump /sdcard/sweet-ime-smoke.xml
adb shell cat /sdcard/sweet-ime-smoke.xml | python3 -c '
import sys
import xml.etree.ElementTree as ET

for field in ET.parse(sys.stdin).iter("node"):
    if field.get("package") == "io.github.sweetime" and field.get("class") == "android.widget.EditText":
        actual = field.get("text")
        if actual == "会議会議":
            break
        sys.exit(f"Expected 会議 committed again, got {actual!r}")
else:
    sys.exit("Sweet IME settings lost its test field")
'
printf '%s\n' 'Sweet IME showed candidates for a hardware keyboard without soft keys'
