"""Generate frozen Unicode 16 lowercase rules for the existing classic protocol profiles."""
import hashlib, json, pathlib, urllib.request
root=pathlib.Path(__file__).resolve().parents[1]
cache=root/'.tmp/unicode-16';cache.mkdir(parents=True,exist_ok=True)
sources={}
expected={'UnicodeData.txt':'ff58e5823bd095166564a006e47d111130813dcf8bf234ef79fa51a870edb48f',
          'SpecialCasing.txt':'8d5de354eef79f2395a54c9c7dcebbaf3d30fc962d0f85611ea97aa973a0c451',
          'DerivedCoreProperties.txt':'39d35161f2954497f69e08bdb9e701493f476a3d30222de20028feda36c1dabd'}
for name in ['UnicodeData.txt','SpecialCasing.txt','DerivedCoreProperties.txt']:
    path=cache/name
    if not path.exists():
        with urllib.request.urlopen('https://www.unicode.org/Public/16.0.0/ucd/'+name,timeout=30) as response:path.write_bytes(response.read())
    sources[name]=hashlib.sha256(path.read_bytes()).hexdigest()
    assert sources[name]==expected[name], 'Unicode source checksum mismatch: '+name
mapping={}
for line in (cache/'UnicodeData.txt').read_text(encoding='utf-8').splitlines():
    fields=line.split(';')
    if fields[13]:mapping[int(fields[0],16)]=[int(fields[13],16)]
for line in (cache/'SpecialCasing.txt').read_text(encoding='utf-8').splitlines():
    fields=line.split('#',1)[0].strip().split(';')
    if len(fields)>=5 and not fields[4].strip():mapping[int(fields[0],16)]=[int(c,16) for c in fields[1].split()]
properties={'Cased':[],'Case_Ignorable':[]}
for line in (cache/'DerivedCoreProperties.txt').read_text(encoding='utf-8').splitlines():
    line=line.split('#',1)[0].strip()
    if not line:continue
    interval,kind,*_=map(str.strip,line.split(';'))
    if kind in properties:
        bounds=interval.split('..');properties[kind].append((int(bounds[0],16),int(bounds[-1],16)))
def rust_string(points):return '"'+''.join('\\u{'+format(c,'x')+'}' for c in points)+'"'
for ranges in properties.values():assert all(end<start for (_,end),(start,_) in zip(ranges,ranges[1:]))
out=['//! Generated Unicode 16.0.0 lowercase data; see tools/generate-classic-unicode.py.',
     '//! Unicode data license: docs/licenses/Unicode-3.0.txt.',
     '// Source SHA-256: '+json.dumps(sources,sort_keys=True),
     'pub const VERSION: (u8,u8,u8) = (16,0,0);',
     'const LOWER: &[(u32,&str)] = &[']
out += ['    (0x'+format(c,'x')+','+rust_string(points)+'),' for c,points in sorted(mapping.items()) if points!=[c]]
out += ['];']
for kind,ranges in properties.items():
    out += ['const '+kind.upper()+': &[(u32,u32)] = &[']
    out += ['    (0x%x,0x%x),'%(start,end) for start,end in ranges]
    out += ['];']
out += ['''fn has(c:char,ranges:&[(u32,u32)]) -> bool {
    let c=u32::from(c);
    ranges.get(ranges.partition_point(|(_,end)|*end<c)).is_some_and(|(start,_)|*start<=c)
}
/// Locale-independent Unicode default lowercase, including Final_Sigma context.
pub fn lowercase(value:&str)->String {
    if value.is_ascii() { return value.to_ascii_lowercase(); }
    let mut result=String::with_capacity(value.len());
    for (index,c) in value.char_indices() {
        if c=='\\u{3a3}' {
            let before=value[..index].chars().rev().find(|c|!has(*c,CASE_IGNORABLE)).is_some_and(|c|has(c,CASED));
            let after=value[index+c.len_utf8()..].chars().find(|c|!has(*c,CASE_IGNORABLE)).is_some_and(|c|has(c,CASED));
            result.push(if before && !after {'\\u{3c2}'} else {'\\u{3c3}'});
        } else if let Ok(index)=LOWER.binary_search_by_key(&u32::from(c),|(key,_)|*key) {
            result.push_str(LOWER[index].1);
        } else {result.push(c);}
    }
    result
}
''']
out += [r"""/// Unicode 16 White_Space, independent of the compiler's character tables.
pub fn is_whitespace(c: char) -> bool {
    matches!(c, '\u{9}'..='\u{d}' | '\u{20}' | '\u{85}' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}')
}
/// Unicode 16 General_Category=Cc.
pub fn is_control(c: char) -> bool {
    matches!(c, '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}')
}
"""]
(root/'src/plugins/classic_unicode.rs').write_bytes(('\n'.join(out)+'\n').encode('utf-8'))
license_path=root/'docs/licenses/Unicode-3.0.txt'
if not license_path.exists():
    with urllib.request.urlopen('https://www.unicode.org/license.txt',timeout=30) as response:license_path.write_bytes(response.read())
(cache/'sources.json').write_text(json.dumps(sources,indent=2)+'\n',encoding='utf-8')
print(json.dumps({'source_sha256':sources,'mapping_rows':len(mapping),'properties':{k:len(v) for k,v in properties.items()}}))
