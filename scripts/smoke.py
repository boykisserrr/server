#!/usr/bin/env python3
"""Smoke test for the main RecFlare Rust flows. Run against a freshly reset server."""
import json, os, urllib.request, urllib.parse, urllib.error, time, sys
BASE = os.environ.get('RECFLARE_URL', 'http://127.0.0.1:8787').rstrip('/')
ok = fail = 0
def req(method, path, body=None, tok=None, form=False, headers=None):
    h = dict(headers or {})
    if tok: h['Authorization'] = 'Bearer ' + tok
    data = None
    if body is not None:
        if isinstance(body, (dict, list)):
            if form:
                data = urllib.parse.urlencode(body, doseq=True).encode()
                h['Content-Type'] = 'application/x-www-form-urlencoded'
            else:
                data = json.dumps(body).encode(); h['Content-Type'] = 'application/json'
        else:
            data = body.encode() if isinstance(body, str) else body
    r = urllib.request.Request(BASE + path, data=data, headers=h, method=method)
    try:
        with urllib.request.urlopen(r) as resp:
            b = resp.read()
            ct = resp.headers.get('content-type', '')
            if 'json' in ct: return resp.status, json.loads(b) if b else None
            return resp.status, b.decode(errors='replace')
    except urllib.error.HTTPError as e:
        b = e.read()
        try: return e.code, json.loads(b) if b else None
        except Exception: return e.code, b.decode(errors='replace')
def check(name, cond, extra=''):
    global ok, fail
    if cond: ok += 1; print('PASS', name)
    else: fail += 1; print('FAIL', name, repr(extra)[:260])

# discovery + health
s, v = req('GET', '/'); check('root discovery', s == 200 and 'Auth' in v and v['Auth'].endswith('/auth'), v)
s, v = req('GET', '/health'); check('health', s == 200 and v['status'] == 'ok', v)
s, v = req('GET', '/ns/'); check('ns', s == 200 and v['Rooms'] == BASE + '/rooms', v)
s, v = req('GET', '/', headers={'Accept': 'text/html'}); check('root discovery browser accept', s == 200 and isinstance(v, dict) and v.get('Auth', '').endswith('/auth'), (s, v))
s, v = req('GET', '/landing'); check('landing page', s == 200 and 'RecFlare' in v, s)

# auth: seeded admin password + refresh + roles + eac + cached login stubs
s, login = req('POST', '/auth/connect/token', {'grant_type': 'password', 'username': 'admin', 'password': 'admin', 'ver': '20230414'}, form=True)
check('admin login', s == 200 and login.get('token_type') == 'Bearer' and login.get('access_token'), login)
T = login.get('access_token', '')
s, v = req('POST', '/auth/connect/token', {'grant_type': 'password', 'username': 'admin', 'password': 'wrong', 'ver': '20230414'}, form=True)
check('bad password refused', s == 400 and v.get('error') == 'invalid_grant', (s, v))
s, r2 = req('POST', '/auth/connect/token', {'grant_type': 'refresh_token', 'refresh_token': login.get('refresh_token', '')}, form=True)
check('refresh token', s == 200 and r2.get('refresh_token') != login.get('refresh_token'), (s, r2))
s, v = req('POST', '/auth/connect/token', {'grant_type': 'refresh_token', 'refresh_token': login.get('refresh_token', '')}, form=True)
check('refresh is single use', s == 400, (s, v))
s, v = req('GET', '/auth/eac/challenge'); check('eac challenge', s == 200 and v == '"AA=="', v)
s, v = req('GET', '/auth/cachedlogin/forplatformid/1/1'); check('cached login stub', s == 200 and v[0]['requirePassword'] is True, v)
s, v = req('GET', '/auth/role/admin/2'); check('admin role lookup', v is True, v)
s, v = req('GET', '/auth/role/developer?id=2&id=1'); check('role filter', v == [2], v)
s, v = req('POST', '/auth/connect/token', {'grant_type': 'create_account', 'username': 'smoketester', 'password': 'testpass', 'ver': '20230414'}, form=True)
check('create account', s == 200 and v.get('access_token'), (s, v))
T2 = v.get('access_token', '') if isinstance(v, dict) else ''
s, v25login = req('POST', '/auth/connect/token', {'grant_type': 'password', 'username': 'smoketester', 'password': 'testpass', 'ver': '20250718'}, form=True)
check('2025 login', s == 200 and v25login.get('access_token'), (s, v25login))
T25 = v25login.get('access_token', '') if isinstance(v25login, dict) else ''

# accounts
s, me = req('GET', '/accounts/account/me', tok=T); check('account me', s == 200 and me['username'] == 'admin' and 'email' in me, me)
s, v = req('GET', '/accounts/account/bulk?id=1&id=2'); check('bulk accounts', s == 200 and [a['username'] for a in v] == ['Coach', 'admin'], v)
s, v = req('GET', '/accounts/account/username/Coach'); check('username lookup', v['accountId'] == 1, v)
s, v = req('GET', '/accounts/account/search?name=admin'); check('search', isinstance(v, list) and any(a['username'] == 'admin' for a in v), v)
s, v = req('PUT', '/accounts/account/me/displayname', {'displayName': 'Site Admin'}, tok=T, form=True); check('set display name', s == 200 and v.get('success') is True, v)
s, me = req('GET', '/accounts/account/me', tok=T); check('display name persisted', me.get('displayName') == 'Site Admin', me)
s, v = req('GET', '/accounts/emojiConfig/whitelistedEmojis'); check('emojis', s == 200 and isinstance(v, list) and len(v) > 20, s)
s, v = req('GET', '/accounts/account/me'); check('account me requires auth', s == 401, s)

# api
s, cfg = req('GET', '/api/api/config/v2'); check('api config v2', s == 200 and 'ShareBaseUrl' in cfg, s)
s, v = req('GET', '/api/api/gameconfigs/v1/all'); check('gameconfigs', s == 200 and isinstance(v, list) and len(v) > 0, s)
s, v25 = req('GET', '/api/api/gameconfigs/v1/all', tok=T25); check('gameconfigs 2025', s == 200 and v25 != v, s)
s, v = req('GET', '/api/api/communityboard/v2/current'); check('community board', s == 200, s)
s, v = req('GET', '/api/api/activities/charades/v1/words/Charades'); check('charades words', s == 200 and isinstance(v, list) and len(v) > 0, s)
# friends with admin(2) and smoke tester(3)
s, v = req('POST', '/api/api/relationships/v2/sendfriendrequest?id=3', tok=T); check('friend request', s == 200 and v.get('RelationshipType') == 1, v)
s, v = req('POST', '/api/api/relationships/v2/acceptfriendrequest?id=2', tok=T2); check('accept friend', s == 200 and v.get('RelationshipType') == 3, v)
s, v = req('GET', '/api/api/relationships/v2/get', tok=T); check('friends list', s == 200 and any(x.get('PlayerID') == 3 and x.get('RelationshipType') == 3 for x in v), v)
s, v = req('POST', '/api/api/messages/v2/send', {'ToPlayerId': '4', 'Type': '30', 'Data': 'hello'}, tok=T, form=True); check('send message api', s == 200 and v.get('success') is True, v)

# rooms
s, v = req('GET', '/rooms/rooms/hot'); check('rooms hot', s == 200 and 'Results' in v and v.get('TotalResults', 0) >= 1, v)
s, v = req('GET', '/rooms/rooms/2'); check('room 2', s == 200 and v.get('RoomId') == 2 and v.get('Name') == 'RecCenter', v)
s, v = req('GET', '/rooms/rooms/search?query=rec'); check('room search', s == 200 and 'Results' in v, v)
s, v = req('GET', '/rooms/featuredrooms/current', tok=T); check('featured rooms hidden for 2023 build', s == 404, (s, v))
s, v = req('GET', '/rooms/featuredrooms/current', tok=T25); check('featured rooms for 2025 build', s == 200 and len(v.get('Rooms', [])) > 0, (s, v))
s, v = req('GET', '/rooms/dormroom/me', tok=T); check('my dorm', s == 200, v)
s, v = req('PUT', '/rooms/rooms/2/interactionby/me/favorite', tok=T); check('favorite room', s == 200, v)
s, v = req('GET', '/rooms/rooms/favoritedby/me', tok=T); check('favorites list', s == 200 and any((x if isinstance(x, int) else x.get('RoomId')) == 2 for x in v), v)
s, v = req('GET', '/rooms/rooms/2/interactionby/me', tok=T); check('room interaction', s == 200, v)

# match
s, v = req('POST', '/match/player/login', {'PlayerId': '2', 'Platform': '0', 'PlatformId': 'local-admin', 'GameVersion': '20230414', 'DeviceClass': '2'}, tok=T, form=True); check('match login', s == 200, v)
s, v = req('GET', '/match/player/connection-info', tok=T); check('connection info', s == 200 and isinstance(v, dict), v)
s, v = req('POST', '/match/matchmake/dorm', tok=T); check('matchmake dorm', s == 200, v)
s, v = req('POST', '/match/player/heartbeat', {'PlayerId': '2'}, tok=T, form=True); check('heartbeat', s == 200, v)
s, v = req('GET', '/match/room/2/instances', tok=T); check('room instances', s == 200, (s, v))
s, v = req('POST', '/match/player/logout', tok=T); check('match logout', s == 200, v)

# playersettings
s, v = req('GET', '/playersettings/'); check('playersettings health', s == 200, v)
s, v = req('PUT', '/playersettings/playersettings', [{'Key': 'someKey', 'Value': 'abc'}], tok=T); check('setting put', s == 200, (s, v))
s, v = req('GET', '/playersettings/playersettings', tok=T); check('setting get', s == 200 and any(x.get('Key') == 'someKey' and x.get('Value') == 'abc' for x in v), (s, v))
s, v = req('DELETE', '/playersettings/playersettings', [{'Key': 'someKey'}], tok=T); check('setting delete', s == 200, (s, v))
s, v = req('GET', '/playersettings/playersettings', tok=T); check('setting deleted', s == 200 and not any(x.get('Key') == 'someKey' for x in v), (s, v))

# econ
s, v = req('GET', '/econ/api/avatar/v2', tok=T); check('avatar get', s == 200, (s, v))
s, v = req('GET', '/econ/api/equipment/v2/getUnlocked', tok=T); check('equipment unlocked', s == 200, (s, v))
s, v = req('GET', '/econ/api/storefronts/v4/balance/1', tok=T); check('balance', s == 200, (s, v))
s, v = req('GET', '/econ/api/consumables/v2/getUnlocked', tok=T); check('consumables unlocked', s == 200, (s, v))

# chat / clubs / lists / discovery / leaderboard / comments / commerce
s, v = req('POST', '/chat/thread/withmembers?ids=2,3', tok=T); check('chat thread with members', s == 200 and isinstance(v, dict), (s, v))
s, v = req('GET', '/clubs/'); check('clubs health', s == 200, (s, v))
s, v = req('GET', '/clubs/club/search?query=test'); check('club search', s == 200, (s, v))
s, v = req('GET', '/lists/'); check('lists health', s == 200, (s, v))
s, v = req('GET', '/discovery/sections/pagesource/WatchHome'); check('discovery page source', s == 200 and isinstance(v, list), (s, v))
s, v = req('GET', '/discovery/sections/bulk?id=Rooms_New_PlayHighlight_TabsTest_Explore'); check('discovery bulk', s == 200 and isinstance(v, list), (s, v))
s, v = req('POST', '/leaderboard/leaderboard/CheckAndSetStat', {'RoomId': 2, 'StatChannel': 1, 'StatValue': 10}, tok=T); check('leaderboard stat', s == 200, (s, v))
s, v = req('POST', '/leaderboard/leaderboard/GetRanks', {'RoomId': 2, 'StatChannel': 1}); check('leaderboard ranks', s == 200 and isinstance(v, dict), (s, v))
s, v = req('GET', '/roomcomments/comments/get/2'); check('room comments', s == 200, (s, v))
s, v = req('GET', '/commerce/api/catalog/v1/all'); check('commerce catalog', s == 200, (s, v))

# media / link / misc
s, v = req('GET', '/cdn/'); check('cdn health', s == 200, (s, v))
s, v = req('GET', '/cdn/config/LoadingScreenTipData'); check('cdn loading tips', s == 200, (s, v))
s, v = req('GET', '/img/DefaultProfileImage.jpg'); check('img fallback', s == 200 and len(v) > 100 if isinstance(v, str) else s == 200, (s, type(v).__name__))
s, v = req('POST', '/link/actionlink', {'codeType': '1', 'validHours': '24'}, tok=T, form=True); check('action link create', s == 200 and isinstance(v, str) and '?a=' in v, (s, v))
s, v = req('POST', '/notify/hub/v1/negotiate?negotiateVersion=1'); check('notify negotiate', s == 200 and v.get('availableTransports'), (s, v))
s, v = req('GET', '/ai/roomieai/user/access', tok=T); check('ai access', s == 200, (s, v))
s, v = req('GET', '/cards/'); check('cards health', s == 200, (s, v))
s, v = req('GET', '/datacollection/'); check('datacollection health', s == 200, (s, v))
s, v = req('GET', '/platformnotifications/'); check('platformnotifications health', s == 200, (s, v))
print(f'RESULT ok={ok} fail={fail}')
sys.exit(0 if fail == 0 else 1)
