def main [...names: string] {
  let url = ($env.FLEET_SERVER_URL? | default "")
  if ($url | is-empty) { error make { msg: "FLEET_SERVER_URL is not set" } }
  let boxes = if ($names | is-empty) {
    ^tofu -chdir=tofu/boxes output -json box_names | from json
  } else {
    $names
  }
  let missing = ($boxes | where {|box| ($env | get -o (token-var $box) | default "" | is-empty) })
  if not ($missing | is-empty) {
    error make { msg: $"no token for: ($missing | str join ', '). Set each as FLEET_BOX_TOKEN_<NAME> in fnox" }
  }
  let script = ($env.FILE_PWD | path join "box-enroll.sh")
  for box in $boxes {
    let token = ($env | get (token-var $box))
    ^scp -q -o BatchMode=yes $script $"agent@($box):.box-enroll.sh"
    let result = ($token | ^ssh -o BatchMode=yes $"agent@($box)" $"sudo sh ./.box-enroll.sh --name ($box) --server-url ($url)")
    print $"($box): ($result | str trim)"
  }
}

def token-var [box: string] {
  $"FLEET_BOX_TOKEN_($box | str upcase | str replace --all '-' '_')"
}
