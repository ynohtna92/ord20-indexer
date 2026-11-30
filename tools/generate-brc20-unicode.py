"""Generate frozen Unicode 17 lowercase rules for the native BRC-20 protocol."""
import hashlib, json, pathlib, urllib.request
root=pathlib.Path(__file__).resolve().parents[1]
cache=root/'.tmp/unicode-17';cache.mkdir(parents=True,exist_ok=True)
sources={}
expected={'UnicodeData.txt':'2e1efc1dcb59c575eedf5ccae60f95229f706ee6d031835247d843c11d96470c',
          'SpecialCasing.txt':'efc25faf19de21b92c1194c111c932e03d2a5eaf18194e33f1156e96de4c9588',
          'DerivedCoreProperties.txt':'24c7fed1195c482faaefd5c1e7eb821c5ee1fb6de07ecdbaa64b56a99da22c08'}
for name in ['UnicodeData.txt','SpecialCasing.txt','DerivedCoreProperties.txt']:
    path=cache/name
    if not path.exists():
        with urllib.request.urlopen('https://www.unicode.org/Public/17.0.0/ucd/'+name,timeout=30) as response:path.write_bytes(response.read())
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
out=['//! Generated Unicode 17.0.0 lowercase data; see tools/generate-brc20-unicode.py.',
     '//! Unicode data license: docs/licenses/Unicode-3.0.txt.',
     '// Source SHA-256: '+json.dumps(sources,sort_keys=True),
     'pub const VERSION: (u8,u8,u8) = (17,0,0);',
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
(root/'src/plugins/brc20/unicode.rs').write_bytes(('\n'.join(out)+'\n').encode('utf-8'))
license_path=root/'docs/licenses/Unicode-3.0.txt'
if not license_path.exists():
    with urllib.request.urlopen('https://www.unicode.org/license.txt',timeout=30) as response:license_path.write_bytes(response.read())
(cache/'sources.json').write_text(json.dumps(sources,indent=2)+'\n',encoding='utf-8')
print(json.dumps({'source_sha256':sources,'mapping_rows':len(mapping),'properties':{k:len(v) for k,v in properties.items()}}))
