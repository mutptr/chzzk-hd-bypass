# chzzk-hd-bypass

치지직 웹 플레이어 JS를 패치해서 내려주는 프록시 서버.
브라우저에서는 Header Editor 확장으로 플레이어 번들 요청만 이 서버로 보낸다.

## 기능

- P2P(그리드) 경로와 저화질 강제 비활성화
- 라이브 시작 광고·중간 광고 건너뛰기
- 라이브 방향키 탐색(←/→ 5초)과 빨리 감기 버튼
- 채팅 시각 표시, 블라인드 처리된 채팅 내용을 빨간색으로 표시

## 설치

1. 브라우저에 Header Editor 확장을 설치한다.
   - Chrome / Chromium 계열: [Header Editor Lite](https://chromewebstore.google.com/detail/header-editor-lite/eningockdidmgiojffjmkdblpjocbhgh)
   - Firefox: [Header Editor](https://addons.mozilla.org/firefox/addon/header-editor/)
   - Edge: [Header Editor](https://microsoftedge.microsoft.com/addons/detail/header-editor/afopnekiinpekooejpchnkgfffaeceko)
2. 이 저장소의 [`HeaderEditor.json`](HeaderEditor.json)을 내려받는다.
3. 툴바의 Header Editor 아이콘 → **관리**(톱니바퀴) → **내보내기 및 가져오기** → **가져오기**에서 내려받은 파일을 선택하고 **저장**을 누른다.
4. 치지직 페이지를 강력 새로고침(`Ctrl`+`Shift`+`R`)한다.

기존에 쓰던 치지직 리다이렉트 규칙이 있으면 끈다.

## 직접 실행

```sh
cargo run --release
```

`0.0.0.0:3000`으로 수신한다. 직접 띄운 서버를 쓰려면 Header Editor 규칙의 **리디렉션 대상**을 `http://127.0.0.1:3000/index-$1.js`처럼 바꾼다.
