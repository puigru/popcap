import sys, collections
a=open(sys.argv[1],'rb').read(); b=open(sys.argv[2],'rb').read()
lo,hi=int(sys.argv[3],16),int(sys.argv[4],16)
d=[i for i in range(lo,min(hi,len(a),len(b))) if a[i]!=b[i]]
print('differences:', len(d), 'first at', hex(0x10000000+d[0]) if d else None)
if d:
    i=d[0]; print('ref ', a[i-16:i+32].hex()); print('ours', b[i-16:i+32].hex())
    print(collections.Counter(hex(0x10000000+(x&~0xfff)) for x in d).most_common(8))
